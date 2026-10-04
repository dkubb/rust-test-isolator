//! Copies recognized immutable dependency libraries into private Cargo targets.
#![expect(
    clippy::implicit_return,
    clippy::question_mark_used,
    reason = "fallible filesystem composition preserves its original cause"
)]
#![expect(
    clippy::redundant_pub_crate,
    reason = "only private pipeline consumers share this boundary"
)]
#![cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "the first default worker caller owns these private admission boundaries"
    )
)]
use crate::target_budget::TargetBudget;
use alloc::collections::{BTreeMap, BTreeSet};
#[cfg(test)]
use std::env::temp_dir;
use std::fs::{self, File, FileTimes, Metadata};
use std::io;
use std::path::{Path, PathBuf};

/// A completed dependency build read by workers through independent copies.
#[derive(Debug)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "only the private pipeline and runners share this donor"
)]
pub(crate) struct Artifacts {
    /// Captured immutable Cargo source roots.
    immutable_roots: Vec<PathBuf>,
    /// The completed, invocation-owned donor target.
    source: PathBuf,
    /// The checkout whose writable units must always rebuild.
    workspace: PathBuf,
}

#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "donor construction precedes worker copying"
)]
impl Artifacts {
    /// Binds a completed donor to the checkout and captured immutable sources.
    #[inline]
    #[must_use]
    pub(crate) const fn new(
        source: PathBuf,
        workspace: PathBuf,
        immutable_roots: Vec<PathBuf>,
    ) -> Self {
        Self {
            immutable_roots,
            source,
            workspace,
        }
    }
    /// Copies admitted dependencies into a fresh worker target.
    pub(crate) fn copy_to(&self, target: &Path) -> io::Result<()> {
        seed(&self.source, target, &self.workspace, &self.immutable_roots)
    }
}

/// Resolves immutable Cargo sources from the invocation's captured Cargo home.
pub(crate) fn immutable_roots(home: &Path) -> Vec<PathBuf> {
    [home.join("registry/src"), home.join("git/checkouts")]
        .into_iter()
        .filter_map(|root| fs::canonicalize(root).ok())
        .collect()
}

/// Copies only fixed-layout, immutable library dependency closures into a fresh target.
/// Unknown formats remain cold; the donor is never a writable worker target.
#[expect(
    clippy::too_many_lines,
    reason = "one complete dependency closure admission precedes atomic publication"
)]
#[expect(
    clippy::return_and_then,
    reason = "filesystem errors are delegated without separate race-dependent branches"
)]
pub(crate) fn seed(
    source: &Path,
    destination: &Path,
    workspace: &Path,
    immutable: &[PathBuf],
) -> io::Result<()> {
    let (parent, canonical_source, canonical_workspace) =
        canonical_roots(source, destination, workspace)?;
    let mut budget = TargetBudget::new(source, 2 * 1024 * 1024 * 1024);
    let mut profiles = Vec::new();
    dependency_profiles(source, &mut profiles, &mut budget)?;
    let mut units = BTreeMap::new();
    let mut hashes = BTreeSet::new();
    let mut tainted = BTreeSet::new();
    for profile in profiles {
        let modern_hash = modern_profile_hash(&profile);
        let deps = profile.join(if modern_hash.is_some() { "out" } else { "deps" });
        let fingerprints = profile.join(if modern_hash.is_some() {
            "fingerprint"
        } else {
            ".fingerprint"
        });
        profile_fingerprints(
            &profile,
            &deps,
            &fingerprints,
            modern_hash,
            source,
            &canonical_source,
            &mut budget,
        )
        .and_then(|admitted_roots| {
            let Some(fingerprint_roots) = admitted_roots else {
                return Ok(());
            };
            budget.read_directory(&deps).and_then(|entries| {
                for entry in entries {
                    let path = entry.path();
                    if path.extension().is_none_or(|extension| extension != "d") {
                        continue;
                    }
                    let stem = path
                        .file_stem()
                        .and_then(|name| name.to_str())
                        .ok_or_else(|| invalid("non-Unicode depinfo name"))?;
                    let Some((crate_name, hash)) = stem.rsplit_once('-') else {
                        continue;
                    };
                    if hash.len() != 16
                        || !hash
                            .bytes()
                            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                    {
                        continue;
                    }
                    if modern_hash.is_some_and(|unit| unit != hash) {
                        return Err(invalid("Cargo artifact disagrees with its enclosing unit"));
                    }
                    if !hashes.insert(hash.to_owned()) {
                        return Err(invalid("duplicate Cargo unit hash"));
                    }
                    let fingerprint = fingerprint_roots
                        .get(hash)
                        .ok_or_else(|| invalid("missing Cargo fingerprint"))?
                        .as_ref()
                        .ok_or_else(|| invalid("ambiguous Cargo fingerprint"))?;
                    fs::symlink_metadata(fingerprint).and_then(|metadata| {
                        metadata
                            .is_dir()
                            .then_some(())
                            .ok_or_else(|| invalid("fingerprint must be a real directory"))
                    })?;
                    let control = fingerprint.join(format!("lib-{crate_name}.json"));
                    // A workspace test/binary unit has no library control to decode.
                    // Unknown immutable units still refuse the entire seed.
                    if fs::symlink_metadata(&control)
                        .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
                        && fs::symlink_metadata(fingerprint.join(format!("lib-{crate_name}")))
                            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
                        && !immutable_sources(
                            &deps,
                            stem,
                            &canonical_workspace,
                            &canonical_source,
                            source,
                            immutable,
                            &mut budget,
                        )?
                    {
                        let identity = non_library_identity(fingerprint, &mut budget)?;
                        tainted.insert(identity);
                        continue;
                    }
                    let dependencies = fingerprint_dependencies(&control, &mut budget)?;
                    let identity = fingerprint_value(&control, &mut budget)?;
                    if ["so", "dylib", "dll"]
                        .iter()
                        .any(|extension| deps.join(format!("lib{stem}.{extension}")).exists())
                    {
                        tainted.insert(identity);
                        continue;
                    }
                    if !immutable_sources(
                        &deps,
                        stem,
                        &canonical_workspace,
                        &canonical_source,
                        source,
                        immutable,
                        &mut budget,
                    )? {
                        tainted.insert(identity);
                        continue;
                    }
                    let mut unit = vec![path.clone()];
                    for extension in ["rlib", "rmeta"] {
                        let library = deps.join(format!("lib{stem}.{extension}"));
                        match regular_metadata(&library, "library must be a regular file") {
                            Ok(_) => unit.push(library),
                            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                            Err(error) => return Err(error),
                        }
                    }
                    if unit.len() == 1 {
                        tainted.insert(identity);
                        continue;
                    }
                    budget.read_directory(fingerprint).and_then(|controls| {
                        for control_entry in controls {
                            let file = control_entry.path();
                            let name = file
                                .file_name()
                                .and_then(|name| name.to_str())
                                .ok_or_else(|| invalid("non-Unicode control name"))?;
                            if ![
                                format!("lib-{crate_name}"),
                                format!("lib-{crate_name}.json"),
                                format!("dep-lib-{crate_name}"),
                                format!("output-lib-{crate_name}"),
                                "invoked.timestamp".to_owned(),
                            ]
                            .contains(&name.to_owned())
                            {
                                return Err(invalid("unsupported library control file"));
                            }
                            budget.read_control(&file)?;
                            unit.push(file);
                        }
                        units.insert(hash.to_owned(), (identity, dependencies, unit));
                        Ok(())
                    })?;
                }
                Ok(())
            })
        })?;
    }
    let identities = units.values().map(|unit| unit.0).collect::<BTreeSet<_>>();
    loop {
        let before = tainted.len();
        for unit in units.values() {
            if unit
                .1
                .iter()
                .any(|dependency| !identities.contains(dependency) || tainted.contains(dependency))
            {
                tainted.insert(unit.0);
            }
        }
        if before == tainted.len() {
            break;
        }
    }
    let payloads = units
        .into_values()
        .filter(|unit| !tainted.contains(&unit.0))
        .flat_map(|(_identity, _dependencies, files)| files)
        .collect::<Vec<_>>();
    if payloads.is_empty() {
        return Err(invalid("no relocatable dependency units"));
    }
    tempfile::tempdir_in(parent).and_then(|staging| {
        payloads
            .into_iter()
            .try_for_each(|path| copy_artifact(source, staging.path(), &path))
            .and_then(|()| {
                fs::write(
                    staging.path().join("CACHEDIR.TAG"),
                    b"Signature: 8a477f597d28d172789f06886806bc55\n",
                )
            })
            .and_then(|()| {
                let nested = staging.path().join("llvm-cov-target");
                if nested.is_dir() {
                    fs::write(
                        nested.join("CACHEDIR.TAG"),
                        b"Signature: 8a477f597d28d172789f06886806bc55\n",
                    )
                } else {
                    Ok(())
                }
            })
            .and_then(|()| fs::rename(staging.path(), destination))
    })
}

/// Requires paired containers without looking up the second after an absent first.
#[expect(
    clippy::return_and_then,
    reason = "filesystem errors are delegated without separate race-dependent branches"
)]
fn paired_containers(deps: &Path, fingerprints: &Path) -> io::Result<bool> {
    deps.try_exists().and_then(|present| {
        if present {
            fingerprints.try_exists()
        } else {
            Ok(false)
        }
    })
}

/// Admits canonical profile containers before indexing their Cargo identities.
#[expect(
    clippy::single_call_fn,
    reason = "seed owns one complete profile admission"
)]
#[expect(
    clippy::return_and_then,
    reason = "filesystem errors are delegated without separate race-dependent branches"
)]
fn profile_fingerprints(
    profile: &Path,
    deps: &Path,
    fingerprints: &Path,
    modern_hash: Option<&str>,
    source: &Path,
    canonical_source: &Path,
    budget: &mut TargetBudget<'_>,
) -> io::Result<Option<BTreeMap<String, Option<PathBuf>>>> {
    paired_containers(deps, fingerprints).and_then(|present| {
        if !present {
            return Ok(None);
        }
        [profile, deps, fingerprints]
            .into_iter()
            .try_for_each(|directory| canonical_directory(directory, source, canonical_source))
            .and_then(|()| {
                modern_hash.map_or_else(
                    || unit_fingerprints(fingerprints, budget).map(Some),
                    |hash| {
                        Ok(Some(BTreeMap::from([(
                            hash.to_owned(),
                            Some(fingerprints.to_path_buf()),
                        )])))
                    },
                )
            })
    })
}

/// Checks real-directory kind before resolving its exact donor-relative location.
#[expect(
    clippy::single_call_fn,
    reason = "profile admission owns canonical container checks"
)]
#[expect(
    clippy::return_and_then,
    reason = "filesystem errors are delegated without separate race-dependent branches"
)]
fn canonical_directory(directory: &Path, source: &Path, canonical_source: &Path) -> io::Result<()> {
    fs::symlink_metadata(directory)
        .and_then(|metadata| {
            if !metadata.is_dir() {
                return Ok(false);
            }
            fs::canonicalize(directory).and_then(|canonical| {
                directory
                    .strip_prefix(source)
                    .map_err(io::Error::other)
                    .map(|relative| canonical == canonical_source.join(relative))
            })
        })
        .and_then(|admitted| {
            admitted
                .then_some(())
                .ok_or_else(|| invalid("leaf containers must be canonical real directories"))
        })
}

/// Recognizes one workspace non-library control before decoding its graph and identity.
#[expect(
    clippy::single_call_fn,
    reason = "seed owns exclusion of workspace unit identities"
)]
#[expect(
    clippy::return_and_then,
    reason = "filesystem errors are delegated without separate race-dependent branches"
)]
fn non_library_identity(fingerprint: &Path, budget: &mut TargetBudget<'_>) -> io::Result<u64> {
    budget.read_directory(fingerprint).and_then(|entries| {
        let controls = entries
            .into_iter()
            .map(|control_entry| control_entry.path())
            .filter(|control_path| {
                control_path
                    .extension()
                    .is_some_and(|extension| extension == "json")
            })
            .collect::<Vec<_>>();
        let mut candidates = controls.iter();
        let excluded = candidates
            .next()
            .ok_or_else(|| invalid("unknown non-library unit control"))?;
        if candidates.next().is_some() {
            return Err(invalid("ambiguous non-library unit control"));
        }
        let name = excluded
            .file_stem()
            .and_then(|name| name.to_str())
            .ok_or_else(|| invalid("unknown non-library unit control"))?;
        if ![
            "test-lib-",
            "bin-",
            "test-bin-",
            "test-integration-test-",
            "example-",
        ]
        .iter()
        .any(|prefix| {
            name.strip_prefix(prefix).is_some_and(|target| {
                !target.is_empty()
                    && target
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
            })
        }) {
            return Err(invalid("unknown non-library unit control"));
        }
        fingerprint_dependencies(excluded, budget)?;
        fingerprint_value(excluded, budget)
    })
}

/// Refuses links and special nodes at both admission and late copy validation.
#[expect(
    clippy::return_and_then,
    reason = "filesystem errors are delegated without separate race-dependent branches"
)]
fn regular_metadata(path: &Path, message: &str) -> io::Result<Metadata> {
    fs::symlink_metadata(path).and_then(|metadata| {
        if metadata.is_file() {
            Ok(metadata)
        } else {
            Err(invalid(message))
        }
    })
}

/// Copies one revalidated payload and preserves its original Cargo timestamps.
#[expect(
    clippy::single_call_fn,
    reason = "seed owns private artifact publication"
)]
#[expect(
    clippy::return_and_then,
    reason = "filesystem errors are delegated without separate race-dependent branches"
)]
fn copy_artifact(source: &Path, staging: &Path, path: &Path) -> io::Result<()> {
    regular_metadata(path, "artifact must remain a regular file").and_then(|metadata| {
        path.strip_prefix(source)
            .map_err(io::Error::other)
            .and_then(|relative| {
                let copied = staging.join(relative);
                // Every admitted payload names a file beneath the private staging root.
                fs::create_dir_all(copied.with_file_name(""))
                    .and_then(|()| fs::copy(path, &copied))
                    .and_then(|_bytes| File::open(&copied))
                    .and_then(|file| preserve_file_times(&file, &metadata))
            })
    })
}

/// Reads accessed then modified time only after the private copy has opened.
#[expect(
    clippy::single_call_fn,
    reason = "artifact copying owns Cargo timestamp preservation"
)]
#[expect(
    clippy::return_and_then,
    reason = "filesystem errors are delegated without separate race-dependent branches"
)]
fn preserve_file_times(file: &File, metadata: &Metadata) -> io::Result<()> {
    metadata
        .accessed()
        .and_then(|accessed| {
            metadata.modified().map(|modified| {
                FileTimes::new()
                    .set_accessed(accessed)
                    .set_modified(modified)
            })
        })
        .and_then(|times| file.set_times(times))
}

/// Admits real, disjoint roots and a fresh destination before any artifact traversal.
#[cfg_attr(
    test,
    expect(
        clippy::single_call_fn,
        reason = "one complete root admission precedes artifact traversal"
    )
)]
#[expect(
    clippy::return_and_then,
    reason = "filesystem errors are delegated without separate race-dependent branches"
)]
fn canonical_roots<'destination>(
    source: &Path,
    destination: &'destination Path,
    workspace: &Path,
) -> io::Result<(&'destination Path, PathBuf, PathBuf)> {
    let parent = destination
        .parent()
        .ok_or_else(|| invalid("destination has no parent"))?;
    let destination_name = destination
        .file_name()
        .ok_or_else(|| invalid("destination has no name"))?;
    let canonical_source = fs::canonicalize(source)?;
    let canonical_workspace = fs::canonicalize(workspace)?;
    let canonical_parent = fs::canonicalize(parent)?;
    [
        source,
        workspace,
        parent,
        &canonical_source,
        &canonical_workspace,
        &canonical_parent,
    ]
    .into_iter()
    .try_for_each(|root| {
        fs::symlink_metadata(root).and_then(|metadata| {
            if !metadata.is_dir()
                || root
                    .as_os_str()
                    .as_encoded_bytes()
                    .iter()
                    .any(|byte| byte.is_ascii_whitespace() || matches!(byte, b':' | b'\\'))
            {
                Err(invalid(
                    "copying requires real roots with supported path syntax",
                ))
            } else {
                Ok(())
            }
        })
    })?;
    let resolved_destination = canonical_parent.join(destination_name);
    if canonical_source.starts_with(&resolved_destination)
        || resolved_destination.starts_with(&canonical_source)
    {
        return Err(invalid("dependency seed roots must be disjoint"));
    }
    match fs::symlink_metadata(destination) {
        Ok(_) => return Err(invalid("dependency destination already exists")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error),
    }
    Ok((parent, canonical_source, canonical_workspace))
}

/// Finds real dependency profiles while pruning generated and unrelated units.
#[expect(
    clippy::return_and_then,
    reason = "filesystem errors are delegated without separate race-dependent branches"
)]
fn dependency_profiles(
    root: &Path,
    profiles: &mut Vec<PathBuf>,
    budget: &mut TargetBudget<'_>,
) -> io::Result<()> {
    paired_containers(&root.join("deps"), &root.join(".fingerprint")).and_then(|present| {
        if present {
            profiles.push(root.to_path_buf());
        }
        budget.read_directory(root).and_then(|entries| {
            entries.into_iter().try_for_each(|entry| {
                if entry.file_name() == "build" {
                    return modern_profiles(&entry.path(), profiles, budget);
                }
                if matches!(
                    entry.file_name().to_str(),
                    Some(
                        "deps"
                            | ".fingerprint"
                            | "build"
                            | "incremental"
                            | "tmp"
                            | "examples"
                            | "nextest"
                            | "mutants.out"
                    )
                ) {
                    return Ok(());
                }
                entry.file_type().and_then(|kind| {
                    if kind.is_dir() {
                        dependency_profiles(&entry.path(), profiles, budget)
                    } else {
                        Ok(())
                    }
                })
            })
        })
    })
}

/// Indexes each bounded legacy fingerprint entry once, retaining ambiguity.
#[expect(
    clippy::single_call_fn,
    reason = "seed owns the per-profile hash index"
)]
fn unit_fingerprints(
    fingerprints: &Path,
    budget: &mut TargetBudget<'_>,
) -> io::Result<BTreeMap<String, Option<PathBuf>>> {
    budget.read_directory(fingerprints).map(|entries| {
        let mut roots = BTreeMap::new();
        for fingerprint in entries {
            let root = fingerprint.path();
            let Some((_, hash)) = root
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.rsplit_once('-'))
                .filter(|pair| is_unit_hash(pair.1))
            else {
                continue;
            };
            roots
                .entry(hash.to_owned())
                .and_modify(|previous| *previous = None)
                .or_insert(Some(root));
        }
        roots
    })
}

/// Binds a modern unit to the hashed build/package/unit enclosure.
#[expect(
    clippy::single_call_fn,
    reason = "seed binds the paired modern containers"
)]
fn modern_profile_hash(profile: &Path) -> Option<&str> {
    profile
        .file_name()
        .and_then(|component| component.to_str())
        .filter(|name| {
            is_unit_hash(name)
                && profile
                    .parent()
                    .and_then(Path::parent)
                    .and_then(Path::file_name)
                    .is_some_and(|component| component == "build")
        })
}

/// Finds only modern hashed package units, without entering generated build trees.
#[expect(
    clippy::single_call_fn,
    reason = "the profile traversal owns modern package admission"
)]
#[expect(
    clippy::return_and_then,
    reason = "filesystem errors are delegated without separate race-dependent branches"
)]
fn modern_profiles(
    build: &Path,
    profiles: &mut Vec<PathBuf>,
    budget: &mut TargetBudget<'_>,
) -> io::Result<()> {
    fs::symlink_metadata(build).and_then(|metadata| {
        if metadata.is_dir() {
            budget.read_directory(build).and_then(|packages| {
                packages
                    .into_iter()
                    .try_for_each(|package| modern_package(&package, profiles, budget))
            })
        } else {
            Ok(())
        }
    })
}

/// Traverses real package directories without interpreting unrelated package entries.
#[expect(
    clippy::single_call_fn,
    reason = "modern profile traversal owns each package"
)]
#[expect(
    clippy::return_and_then,
    reason = "filesystem errors are delegated without separate race-dependent branches"
)]
fn modern_package(
    package: &fs::DirEntry,
    profiles: &mut Vec<PathBuf>,
    budget: &mut TargetBudget<'_>,
) -> io::Result<()> {
    package.file_type().and_then(|kind| {
        if kind.is_dir() {
            budget.read_directory(&package.path()).and_then(|units| {
                units
                    .into_iter()
                    .try_for_each(|unit| modern_unit(&unit, profiles))
            })
        } else {
            Ok(())
        }
    })
}

/// Retains only hashed unit directories with real or absent paired containers.
#[expect(
    clippy::single_call_fn,
    reason = "modern package traversal owns each unit"
)]
#[expect(
    clippy::return_and_then,
    reason = "filesystem errors are delegated without separate race-dependent branches"
)]
fn modern_unit(unit: &fs::DirEntry, profiles: &mut Vec<PathBuf>) -> io::Result<()> {
    unit.file_type().and_then(|kind| {
        if !kind.is_dir()
            || unit
                .file_name()
                .to_str()
                .is_none_or(|name| !is_unit_hash(name))
        {
            return Ok(());
        }
        ["out", "fingerprint"]
            .into_iter()
            .try_for_each(|container| {
                fs::symlink_metadata(unit.path().join(container)).map_or_else(
                    |error| {
                        (error.kind() == io::ErrorKind::NotFound)
                            .then_some(())
                            .ok_or(error)
                    },
                    |metadata| {
                        metadata
                            .is_dir()
                            .then_some(())
                            .ok_or_else(|| invalid("Cargo unit container must be a real directory"))
                    },
                )
            })
            .map(|()| profiles.push(unit.path()))
    })
}

/// Recognizes Cargo's complete lowercase hexadecimal unit identity.
fn is_unit_hash(name: &str) -> bool {
    name.len() == 16
        && name
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Reads Cargo's four-field dependency tuples without assuming unknown layouts.
#[expect(
    clippy::pattern_type_mismatch,
    reason = "the four Cargo tuple fields are borrowed; the paired ref-patterns lint forbids explicit ref bindings"
)]
fn fingerprint_dependencies(path: &Path, budget: &mut TargetBudget<'_>) -> io::Result<Vec<u64>> {
    let json: serde_json::Value = serde_json::from_slice(&budget.read_control(path)?)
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
fn fingerprint_value(path: &Path, budget: &mut TargetBudget<'_>) -> io::Result<u64> {
    let value = String::from_utf8(budget.read_control(&path.with_extension(""))?)
        .map_err(|_source| invalid("non-Unicode Cargo unit fingerprint"))?;
    if value.len() != 16 {
        return Err(invalid("unknown Cargo fingerprint encoding"));
    }
    value
        .bytes()
        .try_fold(0, |fingerprint: u64, byte| {
            let digit = match byte {
                b'0'..=b'9' => byte.wrapping_sub(b'0'),
                b'a'..=b'f' => byte.wrapping_sub(b'a').wrapping_add(10),
                _ => return Err(invalid("unknown Cargo fingerprint encoding")),
            };
            Ok(fingerprint.wrapping_shl(4) | u64::from(digit))
        })
        .map(u64::swap_bytes)
}

/// Refuses unknown depinfo syntax rather than guessing source authority.
fn immutable_sources(
    parent: &Path,
    stem: &str,
    workspace: &Path,
    source: &Path,
    logical_source: &Path,
    immutable: &[PathBuf],
    budget: &mut TargetBudget<'_>,
) -> io::Result<bool> {
    let path = parent.join(format!("{stem}.d"));
    let document = String::from_utf8(budget.read_control(&path)?)
        .map_err(|_source| invalid("non-Unicode Cargo depinfo"))?;
    // Cargo retains the original producer directory after a private copy.
    // The exact unit/hash spelling still binds the rule to this admitted unit.
    let producers = [
        format!("{stem}.d"),
        format!("lib{stem}.rlib"),
        format!("lib{stem}.rmeta"),
    ];
    let mut saw_source = false;
    let seed_paths = [
        source
            .to_str()
            .ok_or_else(|| invalid("non-Unicode seed path"))?,
        logical_source
            .to_str()
            .ok_or_else(|| invalid("non-Unicode seed path"))?,
    ];
    for line in document.split('\n').filter(|line| !line.is_empty()) {
        if let Some(environment) = line.strip_prefix("# env-dep:") {
            if environment.split_once('=').is_some_and(|(_name, value)| {
                seed_paths.into_iter().any(|seed| value.contains(seed))
            }) {
                return Ok(false);
            }
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        if line.contains('\\')
            || line
                .chars()
                .any(|character| character.is_whitespace() && character != ' ')
        {
            return Err(invalid("unsupported leaf depinfo"));
        }
        let (target, dependencies) = line
            .split_once(':')
            .ok_or_else(|| invalid("missing rule delimiter"))?;
        if target.is_empty() || target.contains(' ') || dependencies.contains(':') {
            return Err(invalid("unsupported leaf rule"));
        }
        if dependencies.is_empty() {
            let phony = Path::new(target);
            if !phony.is_absolute()
                || fs::canonicalize(phony).is_ok_and(|canonical| {
                    canonical != phony || !immutable.iter().any(|root| canonical.starts_with(root))
                })
            {
                return Ok(false);
            }
            continue;
        }
        let producer = Path::new(target);
        if !producer.is_absolute()
            || producer
                .parent()
                .and_then(Path::file_name)
                .is_none_or(|name| name != "deps" && name != "out")
            || !producers.iter().any(|name| {
                producer
                    .file_name()
                    .is_some_and(|actual| actual == name.as_str())
            })
        {
            return Err(invalid("unsupported leaf producer"));
        }
        let words = dependencies
            .strip_prefix(' ')
            .ok_or_else(|| invalid("unsupported source delimiter"))?;
        for word in words.split(' ') {
            if word.is_empty() {
                return Err(invalid("empty source path"));
            }
            saw_source = true;
            let dependency = Path::new(word);
            let Ok(canonical) = fs::canonicalize(dependency) else {
                return Ok(false);
            };
            if !dependency.is_absolute()
                || canonical != dependency
                || canonical.starts_with(workspace)
                || canonical.starts_with(source)
                || !immutable.iter().any(|root| canonical.starts_with(root))
            {
                return Ok(false);
            }
        }
    }
    if !saw_source {
        return Err(invalid("depinfo contains no source rules"));
    }
    Ok(true)
}

/// Carries a cold optimization miss without manufacturing verification success.
fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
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
        fixture_depinfo(
            &target
                .join(format!("debug/deps/{name}-{hash}"))
                .display()
                .to_string(),
            &[source_file.display().to_string()],
        ),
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
#[expect(
    clippy::expect_used,
    reason = "the caller fixture emits the same strict native leaf producers"
)]
fn fixture_depinfo(target: &str, sources: &[String]) -> String {
    let names = sources
        .iter()
        .map(|source| source.replace(' ', "\\ "))
        .collect::<Vec<_>>();
    let dependencies = names.join(" ");
    let phony = names.join(":\n");
    let producer = Path::new(target);
    let library = producer.parent().expect("fixture container").join(format!(
        "lib{}.rlib",
        producer
            .file_name()
            .expect("fixture stem")
            .to_string_lossy()
    ));
    format!(
        "{target}.d: {dependencies}\n\n{}: {dependencies}\n\n{phony}:\n",
        library.display()
    )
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
    reason = "direct inline filesystem contracts fail loudly on fixture errors"
)]
mod tests {
    mod artifacts {
        mod new {
            use super::super::super::Artifacts;
            use std::path::{Path, PathBuf};

            #[test]
            fn keeps_the_donor_and_captured_roots_together() {
                let artifacts = Artifacts::new(
                    PathBuf::from("donor"),
                    PathBuf::from("workspace"),
                    vec![PathBuf::from("immutable")],
                );
                assert_eq!(artifacts.source, Path::new("donor"));
                assert_eq!(artifacts.workspace, Path::new("workspace"));
                assert_eq!(artifacts.immutable_roots, vec![PathBuf::from("immutable")]);
            }
        }

        mod copy_to {
            use super::super::super::{Artifacts, fixture_unit};
            use std::{fs, thread};

            #[test]
            fn gives_concurrent_workers_independent_writable_artifacts() {
                let root = tempfile::tempdir().expect("root");
                let target = root.path().join("donor");
                let immutable = fixture_unit(&target, "dependency", "000000000000abcd", &[], false);
                let artifacts = Artifacts::new(
                    target.clone(),
                    root.path().to_path_buf(),
                    vec![immutable.path().to_path_buf()],
                );
                let workers = [root.path().join("unit"), root.path().join("property")];
                thread::scope(|scope| {
                    let handles = workers
                        .iter()
                        .map(|worker| scope.spawn(|| artifacts.copy_to(worker)))
                        .collect::<Vec<_>>();
                    for handle in handles {
                        handle.join().expect("worker").expect("private copy");
                    }
                });
                let relative = "debug/deps/libdependency-000000000000abcd.rlib";
                fs::write(
                    workers.first().expect("unit").join(relative),
                    b"worker update",
                )
                .expect("write");
                assert_eq!(
                    fs::read(workers.last().expect("property").join(relative)).expect("property"),
                    b"dependency"
                );
                assert_eq!(
                    fs::read(target.join(relative)).expect("donor"),
                    b"dependency"
                );
            }
        }
    }
    mod immutable_roots {
        use std::fs;

        #[test]
        fn captures_only_existing_immutable_source_roots() {
            let root = tempfile::tempdir().expect("Cargo home");
            fs::create_dir_all(root.path().join("registry/src")).expect("registry");
            assert_eq!(
                super::super::immutable_roots(root.path()),
                vec![
                    fs::canonicalize(root.path().join("registry/src")).expect("canonical registry")
                ]
            );
        }
    }
    pub(in crate::dependency_seed) mod seed {
        use super::super::{fixture_depinfo, fixture_unit, seed};
        use alloc::collections::BTreeSet;
        #[cfg(unix)]
        use rustix::io::Errno;
        use std::env::temp_dir;
        use std::ffi::OsString;
        use std::fs;
        use std::io;
        #[cfg(unix)]
        use std::io::Error;
        use std::io::ErrorKind;
        #[cfg(target_os = "linux")]
        use std::os::unix::ffi::OsStringExt;
        #[cfg(unix)]
        use std::os::unix::fs::symlink;
        use std::path::{Path, PathBuf};
        const HASH: u64 = 0xdddd_dddd_dddd_dddd;
        pub(in crate::dependency_seed) struct SeedInputFrames {
            pub directories: Vec<(PathBuf, BTreeSet<OsString>)>,
            pub files: Vec<(PathBuf, Vec<u8>)>,
            pub links: Vec<(PathBuf, PathBuf)>,
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) struct SeedRefusalFixture {
            pub admission: AdmissionFixture,
            pub expected_error: String,
            pub expected_kind: ErrorKind,
            pub frames: SeedInputFrames,
            pub workspace: PathBuf,
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) struct DepinfoReadFixture {
            pub admission: AdmissionFixture,
            pub contents: Result<BTreeSet<OsString>, ErrorKind>,
            pub kind: (bool, bool, bool),
            pub link: Result<PathBuf, ErrorKind>,
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) struct DepinfoReadFrame {
            pub directories: Vec<(PathBuf, BTreeSet<OsString>)>,
            pub files: Vec<(PathBuf, Vec<u8>)>,
        }

        pub(in crate::dependency_seed) struct ControlBudgetFixture {
            pub _bytes: Vec<u8>,
            pub _owned: tempfile::TempDir,
            pub control: PathBuf,
            pub donor: PathBuf,
            pub immutable: tempfile::TempDir,
            pub root: PathBuf,
            pub worker: PathBuf,
        }

        pub(in crate::dependency_seed) struct AdmissionFixture {
            pub control: PathBuf,
            pub depinfo: PathBuf,
            pub donor: PathBuf,
            pub owned: tempfile::TempDir,
            pub source: tempfile::TempDir,
            pub worker: PathBuf,
        }

        pub(in crate::dependency_seed) struct ManyUnitsFixture {
            pub _sources: Vec<tempfile::TempDir>,
            pub _temporary: tempfile::TempDir,
            pub donor: PathBuf,
            pub immutable: Vec<PathBuf>,
            pub root: PathBuf,
            pub worker: PathBuf,
        }

        pub(in crate::dependency_seed) struct LeafFixture {
            pub _immutable: tempfile::TempDir,
            pub _temporary: tempfile::TempDir,
            pub _workspace: tempfile::TempDir,
            pub allowed: Vec<PathBuf>,
            pub artifact: &'static str,
            pub destination: PathBuf,
            pub donor: PathBuf,
            pub root: PathBuf,
        }

        pub(in crate::dependency_seed) struct WorkspaceFixture {
            pub _temporary: tempfile::TempDir,
            pub consumer: tempfile::TempDir,
            pub control_root: PathBuf,
            pub donor: PathBuf,
            pub name: &'static str,
            pub plain: tempfile::TempDir,
            pub root: PathBuf,
            pub worker: PathBuf,
            pub workspace: tempfile::TempDir,
        }

        pub(in crate::dependency_seed) struct GraphFixture {
            pub _temporary: tempfile::TempDir,
            pub consumer: tempfile::TempDir,
            pub destination: PathBuf,
            pub donor: PathBuf,
            pub expected: Vec<u8>,
            pub fingerprint: PathBuf,
            pub origin: tempfile::TempDir,
            pub root: PathBuf,
        }

        pub(in crate::dependency_seed) struct ClosureFixture {
            pub _indirect: tempfile::TempDir,
            pub _middle: tempfile::TempDir,
            pub _missing: tempfile::TempDir,
            pub _origin: tempfile::TempDir,
            pub _plain: tempfile::TempDir,
            pub _temporary: tempfile::TempDir,
            pub destination: PathBuf,
            pub donor: PathBuf,
            pub immutable: Vec<PathBuf>,
            pub root: PathBuf,
        }

        pub(in crate::dependency_seed) struct UnknownFixture {
            pub fixture: AdmissionFixture,
            pub independent: tempfile::TempDir,
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) struct AliasFixture {
            pub _alias: PathBuf,
            pub _origin: tempfile::TempDir,
            pub _root: PathBuf,
            pub _temporary: tempfile::TempDir,
            pub _workers: PathBuf,
            pub allowed: Vec<PathBuf>,
            pub destination: PathBuf,
            pub donor: PathBuf,
            pub workspace: PathBuf,
        }

        pub(in crate::dependency_seed) struct EnvironmentFixture {
            pub _temporary: tempfile::TempDir,
            pub depinfo: PathBuf,
            pub destination: PathBuf,
            pub document: String,
            pub donor: PathBuf,
            pub origin: tempfile::TempDir,
            pub root: PathBuf,
        }

        pub(in crate::dependency_seed) struct LayoutFixture {
            pub _profile: PathBuf,
            pub _temporary: tempfile::TempDir,
            pub destination: PathBuf,
            pub donor: PathBuf,
            pub generated: tempfile::TempDir,
            pub origin: tempfile::TempDir,
            pub root: PathBuf,
        }

        pub(in crate::dependency_seed) struct ModernFixture {
            pub _alias: Option<tempfile::TempDir>,
            pub _source: tempfile::TempDir,
            pub _temporary: tempfile::TempDir,
            pub _unit: PathBuf,
            pub destination: PathBuf,
            pub donor: PathBuf,
            pub immutable: Vec<PathBuf>,
            pub root: PathBuf,
        }

        pub(in crate::dependency_seed) struct RelocatedFixture {
            pub _owned: tempfile::TempDir,
            pub first: PathBuf,
            pub root: PathBuf,
            pub second: PathBuf,
            pub source: tempfile::TempDir,
        }
        fn seed_admission_input_frames(
            fixture: &AdmissionFixture,
            donor: &Path,
            controls: &[OsString],
            extra_debug_entries: &[&str],
            extra_fingerprints: &[&str],
        ) -> SeedInputFrames {
            let stem = format!("dependency-{HASH:016x}");
            let deps = donor.join("debug/deps");
            let fingerprint = donor.join("debug/.fingerprint").join(&stem);
            let mut frames = seed_donor_input_frames(donor, fixture.source.path());
            let mut debug_names =
                BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]);
            debug_names.extend(extra_debug_entries.iter().copied().map(OsString::from));
            let mut fingerprint_names = BTreeSet::from([OsString::from(stem.as_str())]);
            fingerprint_names.extend(extra_fingerprints.iter().copied().map(OsString::from));
            let files = [
                deps.join(format!("{stem}.d")),
                deps.join(format!("lib{stem}.rlib")),
            ]
            .into_iter()
            .chain(controls.iter().map(|name| fingerprint.join(name)))
            .collect();
            let unit = seed_input_frames(
                files,
                vec![
                    (donor.join("debug"), debug_names),
                    (
                        deps,
                        BTreeSet::from([
                            OsString::from(format!("{stem}.d")),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (donor.join("debug/.fingerprint"), fingerprint_names),
                    (fingerprint, controls.iter().cloned().collect()),
                ],
                vec![],
            );
            frames.files.extend(unit.files);
            frames.directories.extend(unit.directories);
            frames
        }

        fn seed_donor_input_frames(donor: &Path, immutable: &Path) -> SeedInputFrames {
            seed_input_frames(
                vec![immutable.join("lib.rs")],
                vec![
                    (
                        donor.to_path_buf(),
                        BTreeSet::from([OsString::from("debug")]),
                    ),
                    (
                        immutable.to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                ],
                vec![],
            )
        }

        fn seed_worker_output_frames(fixture: &AdmissionFixture) -> SeedInputFrames {
            let stem = format!("dependency-{HASH:016x}");
            let fingerprint = format!("debug/.fingerprint/{stem}");
            let payloads = [
                format!("debug/deps/{stem}.d"),
                format!("debug/deps/lib{stem}.rlib"),
                format!("{fingerprint}/lib-dependency"),
                format!("{fingerprint}/lib-dependency.json"),
            ];
            let mut files = payloads
                .into_iter()
                .map(|relative| {
                    let expected = fs::read(fixture.donor.join(&relative))
                        .expect("arranged donor payload bytes");
                    (fixture.worker.join(relative), expected)
                })
                .collect::<Vec<_>>();
            files.push((
                fixture.worker.join("CACHEDIR.TAG"),
                b"Signature: 8a477f597d28d172789f06886806bc55\n".to_vec(),
            ));
            SeedInputFrames {
                directories: vec![
                    (
                        fixture.worker.clone(),
                        BTreeSet::from([OsString::from("CACHEDIR.TAG"), OsString::from("debug")]),
                    ),
                    (
                        fixture.worker.join("debug"),
                        BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
                    ),
                    (
                        fixture.worker.join("debug/deps"),
                        BTreeSet::from([
                            OsString::from(format!("{stem}.d")),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (
                        fixture.worker.join("debug/.fingerprint"),
                        BTreeSet::from([OsString::from(stem)]),
                    ),
                    (
                        fixture.worker.join(fingerprint),
                        BTreeSet::from([
                            OsString::from("lib-dependency"),
                            OsString::from("lib-dependency.json"),
                        ]),
                    ),
                ],
                files,
                links: vec![],
            }
        }

        /// Directory entry order is unspecified; complete name sets retain every entry.
        fn seed_input_frames(
            files: Vec<PathBuf>,
            directories: Vec<(PathBuf, BTreeSet<OsString>)>,
            links: Vec<(PathBuf, PathBuf)>,
        ) -> SeedInputFrames {
            let file_frames = files
                .into_iter()
                .map(|path| {
                    let bytes = fs::read(&path).expect("arranged regular input bytes");
                    (path, bytes)
                })
                .collect();
            SeedInputFrames {
                directories,
                files: file_frames,
                links,
            }
        }

        #[cfg(unix)]
        fn seed_refusal_fixture(
            admission: AdmissionFixture,
            workspace: PathBuf,
            expected: &Error,
            frames: SeedInputFrames,
        ) -> SeedRefusalFixture {
            SeedRefusalFixture {
                admission,
                expected_error: expected.to_string(),
                expected_kind: expected.kind(),
                frames,
                workspace,
            }
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn seed_destination_without_parent_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            let mut admission = admission_fixture(hash);
            let workspace = admission.owned.path().to_path_buf();
            let deps = admission.donor.join("debug/deps");
            let fingerprints = admission.donor.join("debug/.fingerprint");
            let stem = format!("dependency-{hash:016x}");
            let library = deps.join(format!("lib{stem}.rlib"));
            admission.worker = PathBuf::new();
            let donor = admission.owned.path().join("donor");
            let frames = seed_input_frames(
                vec![
                    admission.depinfo.clone(),
                    library,
                    admission.control.clone().join("lib-dependency.json"),
                    admission.control.clone().join("lib-dependency"),
                    admission.source.path().join("lib.rs"),
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([OsString::from("donor")]),
                    ),
                    (donor.clone(), BTreeSet::from([OsString::from("debug")])),
                    (
                        donor.join("debug"),
                        BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
                    ),
                    (
                        deps,
                        BTreeSet::from([
                            OsString::from(format!("{stem}.d")),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (fingerprints, BTreeSet::from([OsString::from(stem)])),
                    (
                        admission.control.clone(),
                        BTreeSet::from([
                            OsString::from("lib-dependency"),
                            OsString::from("lib-dependency.json"),
                        ]),
                    ),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                ],
                vec![],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::new(ErrorKind::InvalidData, "destination has no parent"),
                frames,
            )
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn seed_destination_without_name_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            let mut admission = admission_fixture(hash);
            let workspace = admission.owned.path().to_path_buf();
            let deps = admission.donor.join("debug/deps");
            let fingerprints = admission.donor.join("debug/.fingerprint");
            let stem = format!("dependency-{hash:016x}");
            let library = deps.join(format!("lib{stem}.rlib"));
            admission.worker = admission.owned.path().join("..");
            let donor = admission.owned.path().join("donor");
            let frames = seed_input_frames(
                vec![
                    admission.depinfo.clone(),
                    library,
                    admission.control.clone().join("lib-dependency.json"),
                    admission.control.clone().join("lib-dependency"),
                    admission.source.path().join("lib.rs"),
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([OsString::from("donor")]),
                    ),
                    (donor.clone(), BTreeSet::from([OsString::from("debug")])),
                    (
                        donor.join("debug"),
                        BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
                    ),
                    (
                        deps,
                        BTreeSet::from([
                            OsString::from(format!("{stem}.d")),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (fingerprints, BTreeSet::from([OsString::from(stem)])),
                    (
                        admission.control.clone(),
                        BTreeSet::from([
                            OsString::from("lib-dependency"),
                            OsString::from("lib-dependency.json"),
                        ]),
                    ),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                ],
                vec![],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::new(ErrorKind::InvalidData, "destination has no name"),
                frames,
            )
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn seed_file_source_root_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            let mut admission = admission_fixture(hash);
            let workspace = admission.owned.path().to_path_buf();
            let deps = admission.donor.join("debug/deps");
            let fingerprints = admission.donor.join("debug/.fingerprint");
            let stem = format!("dependency-{hash:016x}");
            let library = deps.join(format!("lib{stem}.rlib"));
            admission.donor = admission.owned.path().join("source-file");
            fs::write(&admission.donor, b"source sentinel").expect("source file");
            let donor = admission.owned.path().join("donor");
            let frames = seed_input_frames(
                vec![
                    admission.depinfo.clone(),
                    library,
                    admission.control.clone().join("lib-dependency.json"),
                    admission.control.clone().join("lib-dependency"),
                    admission.source.path().join("lib.rs"),
                    admission.owned.path().join("source-file"),
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([OsString::from("donor"), OsString::from("source-file")]),
                    ),
                    (donor.clone(), BTreeSet::from([OsString::from("debug")])),
                    (
                        donor.join("debug"),
                        BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
                    ),
                    (
                        deps,
                        BTreeSet::from([
                            OsString::from(format!("{stem}.d")),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (fingerprints, BTreeSet::from([OsString::from(stem)])),
                    (
                        admission.control.clone(),
                        BTreeSet::from([
                            OsString::from("lib-dependency"),
                            OsString::from("lib-dependency.json"),
                        ]),
                    ),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                ],
                vec![],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::new(
                    ErrorKind::InvalidData,
                    "copying requires real roots with supported path syntax",
                ),
                frames,
            )
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn seed_file_workspace_root_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            let admission = admission_fixture(hash);
            let deps = admission.donor.join("debug/deps");
            let fingerprints = admission.donor.join("debug/.fingerprint");
            let stem = format!("dependency-{hash:016x}");
            let library = deps.join(format!("lib{stem}.rlib"));
            let workspace = admission.owned.path().join("workspace-file");
            fs::write(&workspace, b"workspace sentinel").expect("workspace file");
            let donor = admission.owned.path().join("donor");
            let frames = seed_input_frames(
                vec![
                    admission.depinfo.clone(),
                    library,
                    admission.control.clone().join("lib-dependency.json"),
                    admission.control.clone().join("lib-dependency"),
                    admission.source.path().join("lib.rs"),
                    admission.owned.path().join("workspace-file"),
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([OsString::from("donor"), OsString::from("workspace-file")]),
                    ),
                    (donor.clone(), BTreeSet::from([OsString::from("debug")])),
                    (
                        donor.join("debug"),
                        BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
                    ),
                    (
                        deps,
                        BTreeSet::from([
                            OsString::from(format!("{stem}.d")),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (fingerprints, BTreeSet::from([OsString::from(stem)])),
                    (
                        admission.control.clone(),
                        BTreeSet::from([
                            OsString::from("lib-dependency"),
                            OsString::from("lib-dependency.json"),
                        ]),
                    ),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                ],
                vec![],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::new(
                    ErrorKind::InvalidData,
                    "copying requires real roots with supported path syntax",
                ),
                frames,
            )
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn seed_source_root_with_space_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            let mut admission = admission_fixture(hash);
            let workspace = admission.owned.path().to_path_buf();
            let stem = format!("dependency-{hash:016x}");
            let renamed = admission.owned.path().join("donor space");
            fs::rename(&admission.donor, &renamed).expect("punctuated source root");
            admission.donor = renamed;
            let donor = admission.donor.clone();
            let frames = seed_input_frames(
                vec![
                    donor.join("debug/deps").join(format!("{stem}.d")),
                    donor.join("debug/deps").join(format!("lib{stem}.rlib")),
                    donor
                        .join("debug/.fingerprint")
                        .join(&stem)
                        .join("lib-dependency.json"),
                    donor
                        .join("debug/.fingerprint")
                        .join(&stem)
                        .join("lib-dependency"),
                    admission.source.path().join("lib.rs"),
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([OsString::from("donor space")]),
                    ),
                    (donor.clone(), BTreeSet::from([OsString::from("debug")])),
                    (
                        donor.join("debug"),
                        BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
                    ),
                    (
                        donor.join("debug/deps"),
                        BTreeSet::from([
                            OsString::from(format!("{stem}.d")),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (
                        donor.join("debug/.fingerprint"),
                        BTreeSet::from([OsString::from(stem.clone())]),
                    ),
                    (
                        donor.join("debug/.fingerprint").join(&stem),
                        BTreeSet::from([
                            OsString::from("lib-dependency"),
                            OsString::from("lib-dependency.json"),
                        ]),
                    ),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                ],
                vec![],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::new(
                    ErrorKind::InvalidData,
                    "copying requires real roots with supported path syntax",
                ),
                frames,
            )
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn seed_source_root_with_colon_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            let mut admission = admission_fixture(hash);
            let workspace = admission.owned.path().to_path_buf();
            let stem = format!("dependency-{hash:016x}");
            let renamed = admission.owned.path().join("donor:colon");
            fs::rename(&admission.donor, &renamed).expect("punctuated source root");
            admission.donor = renamed;
            let donor = admission.donor.clone();
            let frames = seed_input_frames(
                vec![
                    donor.join("debug/deps").join(format!("{stem}.d")),
                    donor.join("debug/deps").join(format!("lib{stem}.rlib")),
                    donor
                        .join("debug/.fingerprint")
                        .join(&stem)
                        .join("lib-dependency.json"),
                    donor
                        .join("debug/.fingerprint")
                        .join(&stem)
                        .join("lib-dependency"),
                    admission.source.path().join("lib.rs"),
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([OsString::from("donor:colon")]),
                    ),
                    (donor.clone(), BTreeSet::from([OsString::from("debug")])),
                    (
                        donor.join("debug"),
                        BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
                    ),
                    (
                        donor.join("debug/deps"),
                        BTreeSet::from([
                            OsString::from(format!("{stem}.d")),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (
                        donor.join("debug/.fingerprint"),
                        BTreeSet::from([OsString::from(stem.clone())]),
                    ),
                    (
                        donor.join("debug/.fingerprint").join(&stem),
                        BTreeSet::from([
                            OsString::from("lib-dependency"),
                            OsString::from("lib-dependency.json"),
                        ]),
                    ),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                ],
                vec![],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::new(
                    ErrorKind::InvalidData,
                    "copying requires real roots with supported path syntax",
                ),
                frames,
            )
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn seed_source_root_with_backslash_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            let mut admission = admission_fixture(hash);
            let workspace = admission.owned.path().to_path_buf();
            let stem = format!("dependency-{hash:016x}");
            let renamed = admission.owned.path().join(r"donor\backslash");
            fs::rename(&admission.donor, &renamed).expect("punctuated source root");
            admission.donor = renamed;
            let donor = admission.donor.clone();
            let frames = seed_input_frames(
                vec![
                    donor.join("debug/deps").join(format!("{stem}.d")),
                    donor.join("debug/deps").join(format!("lib{stem}.rlib")),
                    donor
                        .join("debug/.fingerprint")
                        .join(&stem)
                        .join("lib-dependency.json"),
                    donor
                        .join("debug/.fingerprint")
                        .join(&stem)
                        .join("lib-dependency"),
                    admission.source.path().join("lib.rs"),
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([OsString::from(r"donor\backslash")]),
                    ),
                    (donor.clone(), BTreeSet::from([OsString::from("debug")])),
                    (
                        donor.join("debug"),
                        BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
                    ),
                    (
                        donor.join("debug/deps"),
                        BTreeSet::from([
                            OsString::from(format!("{stem}.d")),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (
                        donor.join("debug/.fingerprint"),
                        BTreeSet::from([OsString::from(stem.clone())]),
                    ),
                    (
                        donor.join("debug/.fingerprint").join(&stem),
                        BTreeSet::from([
                            OsString::from("lib-dependency"),
                            OsString::from("lib-dependency.json"),
                        ]),
                    ),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                ],
                vec![],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::new(
                    ErrorKind::InvalidData,
                    "copying requires real roots with supported path syntax",
                ),
                frames,
            )
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn seed_ancestor_destination_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            let mut admission = admission_fixture(hash);
            let workspace = admission.owned.path().to_path_buf();
            let deps = admission.donor.join("debug/deps");
            let fingerprints = admission.donor.join("debug/.fingerprint");
            let stem = format!("dependency-{hash:016x}");
            let library = deps.join(format!("lib{stem}.rlib"));
            admission.worker = admission.owned.path().to_path_buf();
            let donor = admission.owned.path().join("donor");
            let frames = seed_input_frames(
                vec![
                    admission.depinfo.clone(),
                    library,
                    admission.control.clone().join("lib-dependency.json"),
                    admission.control.clone().join("lib-dependency"),
                    admission.source.path().join("lib.rs"),
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([OsString::from("donor")]),
                    ),
                    (donor.clone(), BTreeSet::from([OsString::from("debug")])),
                    (
                        donor.join("debug"),
                        BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
                    ),
                    (
                        deps,
                        BTreeSet::from([
                            OsString::from(format!("{stem}.d")),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (fingerprints, BTreeSet::from([OsString::from(stem)])),
                    (
                        admission.control.clone(),
                        BTreeSet::from([
                            OsString::from("lib-dependency"),
                            OsString::from("lib-dependency.json"),
                        ]),
                    ),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                ],
                vec![],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::new(
                    ErrorKind::InvalidData,
                    "dependency seed roots must be disjoint",
                ),
                frames,
            )
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn seed_descendant_destination_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            let mut admission = admission_fixture(hash);
            let workspace = admission.owned.path().to_path_buf();
            let deps = admission.donor.join("debug/deps");
            let fingerprints = admission.donor.join("debug/.fingerprint");
            let stem = format!("dependency-{hash:016x}");
            let library = deps.join(format!("lib{stem}.rlib"));
            admission.worker = admission.donor.join("worker");
            let donor = admission.owned.path().join("donor");
            let frames = seed_input_frames(
                vec![
                    admission.depinfo.clone(),
                    library,
                    admission.control.clone().join("lib-dependency.json"),
                    admission.control.clone().join("lib-dependency"),
                    admission.source.path().join("lib.rs"),
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([OsString::from("donor")]),
                    ),
                    (donor.clone(), BTreeSet::from([OsString::from("debug")])),
                    (
                        donor.join("debug"),
                        BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
                    ),
                    (
                        deps,
                        BTreeSet::from([
                            OsString::from(format!("{stem}.d")),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (fingerprints, BTreeSet::from([OsString::from(stem)])),
                    (
                        admission.control.clone(),
                        BTreeSet::from([
                            OsString::from("lib-dependency"),
                            OsString::from("lib-dependency.json"),
                        ]),
                    ),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                ],
                vec![],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::new(
                    ErrorKind::InvalidData,
                    "dependency seed roots must be disjoint",
                ),
                frames,
            )
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn seed_absent_dependency_container_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            let admission = admission_fixture(hash);
            let workspace = admission.owned.path().to_path_buf();
            let deps = admission.donor.join("debug/deps");
            let fingerprints = admission.donor.join("debug/.fingerprint");
            let stem = format!("dependency-{hash:016x}");
            fs::remove_dir_all(&deps).expect("absent deps");
            let donor = admission.owned.path().join("donor");
            let frames = seed_input_frames(
                vec![
                    admission.control.clone().join("lib-dependency.json"),
                    admission.control.clone().join("lib-dependency"),
                    admission.source.path().join("lib.rs"),
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([OsString::from("donor")]),
                    ),
                    (donor.clone(), BTreeSet::from([OsString::from("debug")])),
                    (
                        donor.join("debug"),
                        BTreeSet::from([OsString::from(".fingerprint")]),
                    ),
                    (fingerprints, BTreeSet::from([OsString::from(stem)])),
                    (
                        admission.control.clone(),
                        BTreeSet::from([
                            OsString::from("lib-dependency"),
                            OsString::from("lib-dependency.json"),
                        ]),
                    ),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                ],
                vec![],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::new(ErrorKind::InvalidData, "no relocatable dependency units"),
                frames,
            )
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn seed_absent_fingerprint_container_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            let admission = admission_fixture(hash);
            let stem = format!("dependency-{hash:016x}");
            let workspace = admission.owned.path().to_path_buf();
            let deps = admission.donor.join("debug/deps");
            let fingerprints = admission.donor.join("debug/.fingerprint");
            let library = deps.join(format!("lib{stem}.rlib"));
            fs::remove_dir_all(&fingerprints).expect("absent fingerprints");
            let donor = admission.owned.path().join("donor");
            let frames = seed_input_frames(
                vec![
                    admission.depinfo.clone(),
                    library,
                    admission.source.path().join("lib.rs"),
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([OsString::from("donor")]),
                    ),
                    (donor.clone(), BTreeSet::from([OsString::from("debug")])),
                    (
                        donor.join("debug"),
                        BTreeSet::from([OsString::from("deps")]),
                    ),
                    (
                        deps,
                        BTreeSet::from([
                            OsString::from(format!("{stem}.d")),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                ],
                vec![],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::new(ErrorKind::InvalidData, "no relocatable dependency units"),
                frames,
            )
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn seed_file_dependency_container_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            let admission = admission_fixture(hash);
            let workspace = admission.owned.path().to_path_buf();
            let deps = admission.donor.join("debug/deps");
            let fingerprints = admission.donor.join("debug/.fingerprint");
            let stem = format!("dependency-{hash:016x}");
            fs::remove_dir_all(&deps).expect("remove deps");
            fs::write(&deps, b"container sentinel").expect("file deps");
            let donor = admission.owned.path().join("donor");
            let frames = seed_input_frames(
                vec![
                    admission.control.clone().join("lib-dependency.json"),
                    admission.control.clone().join("lib-dependency"),
                    admission.source.path().join("lib.rs"),
                    deps,
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([OsString::from("donor")]),
                    ),
                    (donor.clone(), BTreeSet::from([OsString::from("debug")])),
                    (
                        donor.join("debug"),
                        BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
                    ),
                    (fingerprints, BTreeSet::from([OsString::from(stem)])),
                    (
                        admission.control.clone(),
                        BTreeSet::from([
                            OsString::from("lib-dependency"),
                            OsString::from("lib-dependency.json"),
                        ]),
                    ),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                ],
                vec![],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::new(
                    ErrorKind::InvalidData,
                    "leaf containers must be canonical real directories",
                ),
                frames,
            )
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn seed_symlink_dependency_container_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            let admission = admission_fixture(hash);
            let workspace = admission.owned.path().to_path_buf();
            let deps = admission.donor.join("debug/deps");
            let fingerprints = admission.donor.join("debug/.fingerprint");
            let stem = format!("dependency-{hash:016x}");
            let retained = admission.owned.path().join("retained-deps");
            fs::rename(&deps, &retained).expect("retained deps");
            symlink(&retained, &deps).expect("alias deps");
            let donor = admission.owned.path().join("donor");
            let frames = seed_input_frames(
                vec![
                    retained.join(format!("{stem}.d")),
                    retained.join(format!("lib{stem}.rlib")),
                    admission.control.clone().join("lib-dependency.json"),
                    admission.control.clone().join("lib-dependency"),
                    admission.source.path().join("lib.rs"),
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([OsString::from("donor"), OsString::from("retained-deps")]),
                    ),
                    (donor.clone(), BTreeSet::from([OsString::from("debug")])),
                    (
                        donor.join("debug"),
                        BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
                    ),
                    (
                        retained.clone(),
                        BTreeSet::from([
                            OsString::from(format!("{stem}.d")),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (fingerprints, BTreeSet::from([OsString::from(stem)])),
                    (
                        admission.control.clone(),
                        BTreeSet::from([
                            OsString::from("lib-dependency"),
                            OsString::from("lib-dependency.json"),
                        ]),
                    ),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                ],
                vec![(deps, retained.clone())],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::new(
                    ErrorKind::InvalidData,
                    "leaf containers must be canonical real directories",
                ),
                frames,
            )
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn seed_file_fingerprint_container_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            let admission = admission_fixture(hash);
            let stem = format!("dependency-{hash:016x}");
            let workspace = admission.owned.path().to_path_buf();
            let deps = admission.donor.join("debug/deps");
            let fingerprints = admission.donor.join("debug/.fingerprint");
            let library = deps.join(format!("lib{stem}.rlib"));
            fs::remove_dir_all(&fingerprints).expect("remove fingerprints");
            fs::write(&fingerprints, b"container sentinel").expect("file fingerprints");
            let donor = admission.owned.path().join("donor");
            let frames = seed_input_frames(
                vec![
                    admission.depinfo.clone(),
                    library,
                    admission.source.path().join("lib.rs"),
                    fingerprints,
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([OsString::from("donor")]),
                    ),
                    (donor.clone(), BTreeSet::from([OsString::from("debug")])),
                    (
                        donor.join("debug"),
                        BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
                    ),
                    (
                        deps,
                        BTreeSet::from([
                            OsString::from(format!("{stem}.d")),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                ],
                vec![],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::new(
                    ErrorKind::InvalidData,
                    "leaf containers must be canonical real directories",
                ),
                frames,
            )
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn seed_symlink_fingerprint_container_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            let admission = admission_fixture(hash);
            let workspace = admission.owned.path().to_path_buf();
            let deps = admission.donor.join("debug/deps");
            let fingerprints = admission.donor.join("debug/.fingerprint");
            let stem = format!("dependency-{hash:016x}");
            let library = deps.join(format!("lib{stem}.rlib"));
            let retained = admission.owned.path().join("retained-fingerprints");
            fs::rename(&fingerprints, &retained).expect("retained fingerprints");
            symlink(&retained, &fingerprints).expect("alias fingerprints");
            let donor = admission.owned.path().join("donor");
            let frames = seed_input_frames(
                vec![
                    admission.depinfo.clone(),
                    library,
                    retained.join(&stem).join("lib-dependency.json"),
                    retained.join(&stem).join("lib-dependency"),
                    admission.source.path().join("lib.rs"),
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([
                            OsString::from("donor"),
                            OsString::from("retained-fingerprints"),
                        ]),
                    ),
                    (donor.clone(), BTreeSet::from([OsString::from("debug")])),
                    (
                        donor.join("debug"),
                        BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
                    ),
                    (
                        deps,
                        BTreeSet::from([
                            OsString::from(format!("{stem}.d")),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (
                        retained.clone(),
                        BTreeSet::from([OsString::from(stem.clone())]),
                    ),
                    (
                        retained.join(&stem),
                        BTreeSet::from([
                            OsString::from("lib-dependency"),
                            OsString::from("lib-dependency.json"),
                        ]),
                    ),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                ],
                vec![(fingerprints, retained.clone())],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::new(
                    ErrorKind::InvalidData,
                    "leaf containers must be canonical real directories",
                ),
                frames,
            )
        }

        #[cfg(target_os = "linux")]
        pub(in crate::dependency_seed) fn seed_non_unicode_depinfo_name_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            use std::os::unix::ffi::OsStringExt as _;
            let admission = admission_fixture(hash);
            let workspace = admission.owned.path().to_path_buf();
            let deps = admission.donor.join("debug/deps");
            let fingerprints = admission.donor.join("debug/.fingerprint");
            let stem = format!("dependency-{hash:016x}");
            let library = deps.join(format!("lib{stem}.rlib"));
            fs::rename(
                &admission.depinfo,
                deps.join(OsString::from_vec(vec![0xff, b'.', b'd'])),
            )
            .expect("non Unicode depinfo");
            let donor = admission.owned.path().join("donor");
            let frames = seed_input_frames(
                vec![
                    deps.join(OsString::from_vec(vec![0xff, b'.', b'd'])),
                    library,
                    admission.control.clone().join("lib-dependency.json"),
                    admission.control.clone().join("lib-dependency"),
                    admission.source.path().join("lib.rs"),
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([OsString::from("donor")]),
                    ),
                    (donor.clone(), BTreeSet::from([OsString::from("debug")])),
                    (
                        donor.join("debug"),
                        BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
                    ),
                    (
                        deps.clone(),
                        BTreeSet::from([
                            OsString::from_vec(vec![0xff, b'.', b'd']),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (fingerprints, BTreeSet::from([OsString::from(stem)])),
                    (
                        admission.control.clone(),
                        BTreeSet::from([
                            OsString::from("lib-dependency"),
                            OsString::from("lib-dependency.json"),
                        ]),
                    ),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                ],
                vec![],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::new(ErrorKind::InvalidData, "non-Unicode depinfo name"),
                frames,
            )
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn seed_depinfo_without_hash_separator_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            let admission = admission_fixture(hash);
            let workspace = admission.owned.path().to_path_buf();
            let deps = admission.donor.join("debug/deps");
            let fingerprints = admission.donor.join("debug/.fingerprint");
            let stem = format!("dependency-{hash:016x}");
            let library = deps.join(format!("lib{stem}.rlib"));
            fs::rename(&admission.depinfo, deps.join("dependency.d")).expect("no separator");
            let donor = admission.owned.path().join("donor");
            let frames = seed_input_frames(
                vec![
                    deps.join("dependency.d"),
                    library,
                    admission.control.clone().join("lib-dependency.json"),
                    admission.control.clone().join("lib-dependency"),
                    admission.source.path().join("lib.rs"),
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([OsString::from("donor")]),
                    ),
                    (donor.clone(), BTreeSet::from([OsString::from("debug")])),
                    (
                        donor.join("debug"),
                        BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
                    ),
                    (
                        deps.clone(),
                        BTreeSet::from([
                            OsString::from("dependency.d"),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (fingerprints, BTreeSet::from([OsString::from(stem)])),
                    (
                        admission.control.clone(),
                        BTreeSet::from([
                            OsString::from("lib-dependency"),
                            OsString::from("lib-dependency.json"),
                        ]),
                    ),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                ],
                vec![],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::new(ErrorKind::InvalidData, "no relocatable dependency units"),
                frames,
            )
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn seed_short_depinfo_hash_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            let admission = admission_fixture(hash);
            let workspace = admission.owned.path().to_path_buf();
            let deps = admission.donor.join("debug/deps");
            let fingerprints = admission.donor.join("debug/.fingerprint");
            let stem = format!("dependency-{hash:016x}");
            let library = deps.join(format!("lib{stem}.rlib"));
            fs::rename(&admission.depinfo, deps.join("dependency-abcd.d")).expect("short hash");
            let donor = admission.owned.path().join("donor");
            let frames = seed_input_frames(
                vec![
                    deps.join("dependency-abcd.d"),
                    library,
                    admission.control.clone().join("lib-dependency.json"),
                    admission.control.clone().join("lib-dependency"),
                    admission.source.path().join("lib.rs"),
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([OsString::from("donor")]),
                    ),
                    (donor.clone(), BTreeSet::from([OsString::from("debug")])),
                    (
                        donor.join("debug"),
                        BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
                    ),
                    (
                        deps.clone(),
                        BTreeSet::from([
                            OsString::from("dependency-abcd.d"),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (fingerprints, BTreeSet::from([OsString::from(stem)])),
                    (
                        admission.control.clone(),
                        BTreeSet::from([
                            OsString::from("lib-dependency"),
                            OsString::from("lib-dependency.json"),
                        ]),
                    ),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                ],
                vec![],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::new(ErrorKind::InvalidData, "no relocatable dependency units"),
                frames,
            )
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn seed_non_hex_depinfo_hash_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            let admission = admission_fixture(hash);
            let workspace = admission.owned.path().to_path_buf();
            let deps = admission.donor.join("debug/deps");
            let fingerprints = admission.donor.join("debug/.fingerprint");
            let stem = format!("dependency-{hash:016x}");
            let library = deps.join(format!("lib{stem}.rlib"));
            fs::rename(
                &admission.depinfo,
                deps.join("dependency-gggggggggggggggg.d"),
            )
            .expect("non hex hash");
            let donor = admission.owned.path().join("donor");
            let frames = seed_input_frames(
                vec![
                    deps.join("dependency-gggggggggggggggg.d"),
                    library,
                    admission.control.clone().join("lib-dependency.json"),
                    admission.control.clone().join("lib-dependency"),
                    admission.source.path().join("lib.rs"),
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([OsString::from("donor")]),
                    ),
                    (donor.clone(), BTreeSet::from([OsString::from("debug")])),
                    (
                        donor.join("debug"),
                        BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
                    ),
                    (
                        deps.clone(),
                        BTreeSet::from([
                            OsString::from("dependency-gggggggggggggggg.d"),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (fingerprints, BTreeSet::from([OsString::from(stem)])),
                    (
                        admission.control.clone(),
                        BTreeSet::from([
                            OsString::from("lib-dependency"),
                            OsString::from("lib-dependency.json"),
                        ]),
                    ),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                ],
                vec![],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::new(ErrorKind::InvalidData, "no relocatable dependency units"),
                frames,
            )
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn seed_duplicate_unit_hash_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            let admission = admission_fixture(hash);
            let workspace = admission.owned.path().to_path_buf();
            let deps = admission.donor.join("debug/deps");
            let fingerprints = admission.donor.join("debug/.fingerprint");
            let stem = format!("dependency-{hash:016x}");
            let library = deps.join(format!("lib{stem}.rlib"));
            let second = admission.donor.join("other-target/debug");
            let second_deps = second.join("deps");
            let second_control = second.join(".fingerprint").join(&stem);
            fs::create_dir_all(&second_deps).expect("second deps");
            fs::create_dir_all(&second_control).expect("second fingerprint container");
            fs::write(
                second_deps.join(format!("{stem}.d")),
                fixture_depinfo(
                    &second_deps.join(&stem).display().to_string(),
                    &[admission.source.path().join("lib.rs").display().to_string()],
                ),
            )
            .expect("second depinfo");
            fs::copy(&library, second_deps.join(format!("lib{stem}.rlib")))
                .expect("second library");
            for name in ["lib-dependency.json", "lib-dependency"] {
                fs::copy(admission.control.join(name), second_control.join(name))
                    .expect("second fingerprint");
            }
            let donor = admission.owned.path().join("donor");
            let profile_names = BTreeSet::from(["deps", ".fingerprint"].map(OsString::from));
            let control_names =
                BTreeSet::from(["lib-dependency", "lib-dependency.json"].map(OsString::from));
            let frames = seed_input_frames(
                vec![
                    admission.depinfo.clone(),
                    library,
                    admission.control.clone().join("lib-dependency.json"),
                    admission.control.clone().join("lib-dependency"),
                    admission.source.path().join("lib.rs"),
                    second_deps.join(format!("{stem}.d")),
                    second_deps.join(format!("lib{stem}.rlib")),
                    second_control.join("lib-dependency.json"),
                    second_control.join("lib-dependency"),
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([OsString::from("donor")]),
                    ),
                    (
                        donor.clone(),
                        BTreeSet::from([OsString::from("debug"), OsString::from("other-target")]),
                    ),
                    (donor.join("debug"), profile_names.clone()),
                    (
                        deps,
                        BTreeSet::from([
                            OsString::from(format!("{stem}.d")),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (
                        fingerprints,
                        BTreeSet::from([OsString::from(stem.as_str())]),
                    ),
                    (admission.control.clone(), control_names.clone()),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                    (
                        donor.join("other-target"),
                        BTreeSet::from([OsString::from("debug")]),
                    ),
                    (second.clone(), profile_names),
                    (
                        second_deps,
                        BTreeSet::from([
                            OsString::from(format!("{stem}.d")),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (
                        second.join(".fingerprint"),
                        BTreeSet::from([OsString::from(stem)]),
                    ),
                    (second_control, control_names),
                ],
                vec![],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::new(ErrorKind::InvalidData, "duplicate Cargo unit hash"),
                frames,
            )
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn seed_malformed_fingerprint_json_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            let admission = admission_fixture(hash);
            let workspace = admission.owned.path().to_path_buf();
            let deps = admission.donor.join("debug/deps");
            let fingerprints = admission.donor.join("debug/.fingerprint");
            let stem = format!("dependency-{hash:016x}");
            let library = deps.join(format!("lib{stem}.rlib"));
            fs::write(admission.control.join("lib-dependency.json"), b"{malformed")
                .expect("malformed JSON");
            let donor = admission.owned.path().join("donor");
            let frames = seed_input_frames(
                vec![
                    admission.depinfo.clone(),
                    library,
                    admission.control.clone().join("lib-dependency.json"),
                    admission.control.clone().join("lib-dependency"),
                    admission.source.path().join("lib.rs"),
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([OsString::from("donor")]),
                    ),
                    (donor.clone(), BTreeSet::from([OsString::from("debug")])),
                    (
                        donor.join("debug"),
                        BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
                    ),
                    (
                        deps,
                        BTreeSet::from([
                            OsString::from(format!("{stem}.d")),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (fingerprints, BTreeSet::from([OsString::from(stem)])),
                    (
                        admission.control.clone(),
                        BTreeSet::from([
                            OsString::from("lib-dependency"),
                            OsString::from("lib-dependency.json"),
                        ]),
                    ),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                ],
                vec![],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::new(ErrorKind::InvalidData, "malformed Cargo fingerprint JSON"),
                frames,
            )
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn seed_non_array_dependency_graph_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            let admission = admission_fixture(hash);
            let workspace = admission.owned.path().to_path_buf();
            let deps = admission.donor.join("debug/deps");
            let fingerprints = admission.donor.join("debug/.fingerprint");
            let stem = format!("dependency-{hash:016x}");
            let library = deps.join(format!("lib{stem}.rlib"));
            fs::write(
                admission.control.join("lib-dependency.json"),
                b"{\"deps\":null}",
            )
            .expect("non array deps");
            let donor = admission.owned.path().join("donor");
            let frames = seed_input_frames(
                vec![
                    admission.depinfo.clone(),
                    library,
                    admission.control.clone().join("lib-dependency.json"),
                    admission.control.clone().join("lib-dependency"),
                    admission.source.path().join("lib.rs"),
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([OsString::from("donor")]),
                    ),
                    (donor.clone(), BTreeSet::from([OsString::from("debug")])),
                    (
                        donor.join("debug"),
                        BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
                    ),
                    (
                        deps,
                        BTreeSet::from([
                            OsString::from(format!("{stem}.d")),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (fingerprints, BTreeSet::from([OsString::from(stem)])),
                    (
                        admission.control.clone(),
                        BTreeSet::from([
                            OsString::from("lib-dependency"),
                            OsString::from("lib-dependency.json"),
                        ]),
                    ),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                ],
                vec![],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::new(ErrorKind::InvalidData, "missing Cargo dependency graph"),
                frames,
            )
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn seed_short_unit_identity_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            let admission = admission_fixture(hash);
            let workspace = admission.owned.path().to_path_buf();
            let deps = admission.donor.join("debug/deps");
            let fingerprints = admission.donor.join("debug/.fingerprint");
            let stem = format!("dependency-{hash:016x}");
            let library = deps.join(format!("lib{stem}.rlib"));
            fs::write(admission.control.join("lib-dependency"), b"abc").expect("short identity");
            let donor = admission.owned.path().join("donor");
            let frames = seed_input_frames(
                vec![
                    admission.depinfo.clone(),
                    library,
                    admission.control.clone().join("lib-dependency.json"),
                    admission.control.clone().join("lib-dependency"),
                    admission.source.path().join("lib.rs"),
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([OsString::from("donor")]),
                    ),
                    (donor.clone(), BTreeSet::from([OsString::from("debug")])),
                    (
                        donor.join("debug"),
                        BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
                    ),
                    (
                        deps,
                        BTreeSet::from([
                            OsString::from(format!("{stem}.d")),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (fingerprints, BTreeSet::from([OsString::from(stem)])),
                    (
                        admission.control.clone(),
                        BTreeSet::from([
                            OsString::from("lib-dependency"),
                            OsString::from("lib-dependency.json"),
                        ]),
                    ),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                ],
                vec![],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::new(ErrorKind::InvalidData, "unknown Cargo fingerprint encoding"),
                frames,
            )
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn seed_non_hex_unit_identity_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            let admission = admission_fixture(hash);
            let workspace = admission.owned.path().to_path_buf();
            let deps = admission.donor.join("debug/deps");
            let fingerprints = admission.donor.join("debug/.fingerprint");
            let stem = format!("dependency-{hash:016x}");
            let library = deps.join(format!("lib{stem}.rlib"));
            fs::write(
                admission.control.join("lib-dependency"),
                b"gggggggggggggggg",
            )
            .expect("non hex identity");
            let donor = admission.owned.path().join("donor");
            let frames = seed_input_frames(
                vec![
                    admission.depinfo.clone(),
                    library,
                    admission.control.clone().join("lib-dependency.json"),
                    admission.control.clone().join("lib-dependency"),
                    admission.source.path().join("lib.rs"),
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([OsString::from("donor")]),
                    ),
                    (donor.clone(), BTreeSet::from([OsString::from("debug")])),
                    (
                        donor.join("debug"),
                        BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
                    ),
                    (
                        deps,
                        BTreeSet::from([
                            OsString::from(format!("{stem}.d")),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (fingerprints, BTreeSet::from([OsString::from(stem)])),
                    (
                        admission.control.clone(),
                        BTreeSet::from([
                            OsString::from("lib-dependency"),
                            OsString::from("lib-dependency.json"),
                        ]),
                    ),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                ],
                vec![],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::new(ErrorKind::InvalidData, "unknown Cargo fingerprint encoding"),
                frames,
            )
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn seed_dynamic_library_sibling_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            let admission = admission_fixture(hash);
            let workspace = admission.owned.path().to_path_buf();
            let deps = admission.donor.join("debug/deps");
            let fingerprints = admission.donor.join("debug/.fingerprint");
            let stem = format!("dependency-{hash:016x}");
            let library = deps.join(format!("lib{stem}.rlib"));
            fs::write(deps.join(format!("lib{stem}.so")), b"dynamic sentinel")
                .expect("dynamic sibling");
            let donor = admission.owned.path().join("donor");
            let frames = seed_input_frames(
                vec![
                    admission.depinfo.clone(),
                    library,
                    admission.control.clone().join("lib-dependency.json"),
                    admission.control.clone().join("lib-dependency"),
                    admission.source.path().join("lib.rs"),
                    deps.join(format!("lib{stem}.so")),
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([OsString::from("donor")]),
                    ),
                    (donor.clone(), BTreeSet::from([OsString::from("debug")])),
                    (
                        donor.join("debug"),
                        BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
                    ),
                    (
                        deps.clone(),
                        BTreeSet::from([
                            OsString::from(format!("{stem}.d")),
                            OsString::from(format!("lib{stem}.rlib")),
                            OsString::from(format!("lib{stem}.so")),
                        ]),
                    ),
                    (fingerprints, BTreeSet::from([OsString::from(stem)])),
                    (
                        admission.control.clone(),
                        BTreeSet::from([
                            OsString::from("lib-dependency"),
                            OsString::from("lib-dependency.json"),
                        ]),
                    ),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                ],
                vec![],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::new(ErrorKind::InvalidData, "no relocatable dependency units"),
                frames,
            )
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn seed_absent_library_payloads_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            let admission = admission_fixture(hash);
            let workspace = admission.owned.path().to_path_buf();
            let deps = admission.donor.join("debug/deps");
            let fingerprints = admission.donor.join("debug/.fingerprint");
            let stem = format!("dependency-{hash:016x}");
            let library = deps.join(format!("lib{stem}.rlib"));
            fs::remove_file(&library).expect("missing library");
            let donor = admission.owned.path().join("donor");
            let frames = seed_input_frames(
                vec![
                    admission.depinfo.clone(),
                    admission.control.clone().join("lib-dependency.json"),
                    admission.control.clone().join("lib-dependency"),
                    admission.source.path().join("lib.rs"),
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([OsString::from("donor")]),
                    ),
                    (donor.clone(), BTreeSet::from([OsString::from("debug")])),
                    (
                        donor.join("debug"),
                        BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
                    ),
                    (deps, BTreeSet::from([OsString::from(format!("{stem}.d"))])),
                    (fingerprints, BTreeSet::from([OsString::from(stem)])),
                    (
                        admission.control.clone(),
                        BTreeSet::from([
                            OsString::from("lib-dependency"),
                            OsString::from("lib-dependency.json"),
                        ]),
                    ),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                ],
                vec![],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::new(ErrorKind::InvalidData, "no relocatable dependency units"),
                frames,
            )
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn seed_directory_library_payload_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            let admission = admission_fixture(hash);
            let workspace = admission.owned.path().to_path_buf();
            let deps = admission.donor.join("debug/deps");
            let fingerprints = admission.donor.join("debug/.fingerprint");
            let stem = format!("dependency-{hash:016x}");
            let library = deps.join(format!("lib{stem}.rlib"));
            fs::remove_file(&library).expect("remove library");
            fs::create_dir_all(&library).expect("directory library");
            let donor = admission.owned.path().join("donor");
            let frames = seed_input_frames(
                vec![
                    admission.depinfo.clone(),
                    admission.control.clone().join("lib-dependency.json"),
                    admission.control.clone().join("lib-dependency"),
                    admission.source.path().join("lib.rs"),
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([OsString::from("donor")]),
                    ),
                    (donor.clone(), BTreeSet::from([OsString::from("debug")])),
                    (
                        donor.join("debug"),
                        BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
                    ),
                    (
                        deps,
                        BTreeSet::from([
                            OsString::from(format!("{stem}.d")),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (fingerprints, BTreeSet::from([OsString::from(stem)])),
                    (
                        admission.control.clone(),
                        BTreeSet::from([
                            OsString::from("lib-dependency"),
                            OsString::from("lib-dependency.json"),
                        ]),
                    ),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                    (library, BTreeSet::new()),
                ],
                vec![],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::new(ErrorKind::InvalidData, "library must be a regular file"),
                frames,
            )
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn seed_unknown_control_name_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            let admission = admission_fixture(hash);
            let workspace = admission.owned.path().to_path_buf();
            let deps = admission.donor.join("debug/deps");
            let fingerprints = admission.donor.join("debug/.fingerprint");
            let stem = format!("dependency-{hash:016x}");
            let library = deps.join(format!("lib{stem}.rlib"));
            fs::write(
                admission.control.join("unknown-control"),
                b"control sentinel",
            )
            .expect("unknown control");
            let donor = admission.owned.path().join("donor");
            let frames = seed_input_frames(
                vec![
                    admission.depinfo.clone(),
                    library,
                    admission.control.clone().join("lib-dependency.json"),
                    admission.control.clone().join("lib-dependency"),
                    admission.source.path().join("lib.rs"),
                    admission.control.join("unknown-control"),
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([OsString::from("donor")]),
                    ),
                    (donor.clone(), BTreeSet::from([OsString::from("debug")])),
                    (
                        donor.join("debug"),
                        BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
                    ),
                    (
                        deps,
                        BTreeSet::from([
                            OsString::from(format!("{stem}.d")),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (fingerprints, BTreeSet::from([OsString::from(stem)])),
                    (
                        admission.control.clone(),
                        BTreeSet::from([
                            OsString::from("lib-dependency"),
                            OsString::from("lib-dependency.json"),
                            OsString::from("unknown-control"),
                        ]),
                    ),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                ],
                vec![],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::new(ErrorKind::InvalidData, "unsupported library control file"),
                frames,
            )
        }

        #[cfg(target_os = "linux")]
        pub(in crate::dependency_seed) fn seed_non_unicode_control_name_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            use std::os::unix::ffi::OsStringExt as _;
            let admission = admission_fixture(hash);
            let workspace = admission.owned.path().to_path_buf();
            let deps = admission.donor.join("debug/deps");
            let fingerprints = admission.donor.join("debug/.fingerprint");
            let stem = format!("dependency-{hash:016x}");
            let library = deps.join(format!("lib{stem}.rlib"));
            fs::write(
                admission.control.join(OsString::from_vec(vec![0xff])),
                b"control sentinel",
            )
            .expect("non Unicode control");
            let donor = admission.owned.path().join("donor");
            let frames = seed_input_frames(
                vec![
                    admission.depinfo.clone(),
                    library,
                    admission.control.clone().join("lib-dependency.json"),
                    admission.control.clone().join("lib-dependency"),
                    admission.source.path().join("lib.rs"),
                    admission.control.join(OsString::from_vec(vec![0xff])),
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([OsString::from("donor")]),
                    ),
                    (donor.clone(), BTreeSet::from([OsString::from("debug")])),
                    (
                        donor.join("debug"),
                        BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
                    ),
                    (
                        deps,
                        BTreeSet::from([
                            OsString::from(format!("{stem}.d")),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (fingerprints, BTreeSet::from([OsString::from(stem)])),
                    (
                        admission.control.clone(),
                        BTreeSet::from([
                            OsString::from("lib-dependency"),
                            OsString::from("lib-dependency.json"),
                            OsString::from_vec(vec![0xff]),
                        ]),
                    ),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                ],
                vec![],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::new(ErrorKind::InvalidData, "non-Unicode control name"),
                frames,
            )
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn seed_directory_optional_control_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            let admission = admission_fixture(hash);
            let workspace = admission.owned.path().to_path_buf();
            let deps = admission.donor.join("debug/deps");
            let fingerprints = admission.donor.join("debug/.fingerprint");
            let stem = format!("dependency-{hash:016x}");
            let library = deps.join(format!("lib{stem}.rlib"));
            fs::create_dir_all(admission.control.join("output-lib-dependency"))
                .expect("directory control");
            let donor = admission.owned.path().join("donor");
            let frames = seed_input_frames(
                vec![
                    admission.depinfo.clone(),
                    library,
                    admission.control.clone().join("lib-dependency.json"),
                    admission.control.clone().join("lib-dependency"),
                    admission.source.path().join("lib.rs"),
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([OsString::from("donor")]),
                    ),
                    (donor.clone(), BTreeSet::from([OsString::from("debug")])),
                    (
                        donor.join("debug"),
                        BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
                    ),
                    (
                        deps,
                        BTreeSet::from([
                            OsString::from(format!("{stem}.d")),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (fingerprints, BTreeSet::from([OsString::from(stem)])),
                    (
                        admission.control.clone(),
                        BTreeSet::from([
                            OsString::from("lib-dependency"),
                            OsString::from("lib-dependency.json"),
                            OsString::from("output-lib-dependency"),
                        ]),
                    ),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                    (
                        admission.control.join("output-lib-dependency"),
                        BTreeSet::new(),
                    ),
                ],
                vec![],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::new(ErrorKind::InvalidData, "control must be a regular file"),
                frames,
            )
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn seed_unsupported_target_directory_name_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            let admission = admission_fixture(hash);
            let workspace = admission.owned.path().to_path_buf();
            let stem = format!("dependency-{hash:016x}");
            fs::rename(
                admission.donor.join("debug"),
                admission.owned.path().join("retained-debug"),
            )
            .expect("retain original profile");
            fs::create_dir_all(admission.donor.join("invalid-!target/debug"))
                .expect("unknown profile");
            let donor = admission.owned.path().join("donor");
            let frames = seed_input_frames(
                vec![
                    admission
                        .owned
                        .path()
                        .join("retained-debug/deps")
                        .join(format!("{stem}.d")),
                    admission
                        .owned
                        .path()
                        .join("retained-debug/deps")
                        .join(format!("lib{stem}.rlib")),
                    admission
                        .owned
                        .path()
                        .join("retained-debug/.fingerprint")
                        .join(&stem)
                        .join("lib-dependency.json"),
                    admission
                        .owned
                        .path()
                        .join("retained-debug/.fingerprint")
                        .join(&stem)
                        .join("lib-dependency"),
                    admission.source.path().join("lib.rs"),
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([OsString::from("donor"), OsString::from("retained-debug")]),
                    ),
                    (
                        donor.clone(),
                        BTreeSet::from([OsString::from("invalid-!target")]),
                    ),
                    (
                        admission.owned.path().join("retained-debug"),
                        BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
                    ),
                    (
                        admission.owned.path().join("retained-debug/deps"),
                        BTreeSet::from([
                            OsString::from(format!("{stem}.d")),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (
                        admission.owned.path().join("retained-debug/.fingerprint"),
                        BTreeSet::from([OsString::from(stem.clone())]),
                    ),
                    (
                        admission
                            .owned
                            .path()
                            .join("retained-debug/.fingerprint")
                            .join(&stem),
                        BTreeSet::from([
                            OsString::from("lib-dependency"),
                            OsString::from("lib-dependency.json"),
                        ]),
                    ),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                    (
                        donor.join("invalid-!target"),
                        BTreeSet::from([OsString::from("debug")]),
                    ),
                    (donor.join("invalid-!target/debug"), BTreeSet::new()),
                ],
                vec![],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::new(ErrorKind::InvalidData, "no relocatable dependency units"),
                frames,
            )
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn seed_file_fingerprint_entry_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            let admission = admission_fixture(hash);
            let workspace = admission.owned.path().to_path_buf();
            let deps = admission.donor.join("debug/deps");
            let fingerprints = admission.donor.join("debug/.fingerprint");
            let stem = format!("dependency-{hash:016x}");
            let library = deps.join(format!("lib{stem}.rlib"));
            fs::remove_dir_all(&admission.control).expect("remove fingerprint");
            fs::write(&admission.control, b"fingerprint sentinel").expect("file fingerprint");
            let donor = admission.owned.path().join("donor");
            let frames = seed_input_frames(
                vec![
                    admission.depinfo.clone(),
                    library,
                    admission.source.path().join("lib.rs"),
                    admission.control.clone(),
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([OsString::from("donor")]),
                    ),
                    (donor.clone(), BTreeSet::from([OsString::from("debug")])),
                    (
                        donor.join("debug"),
                        BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
                    ),
                    (
                        deps,
                        BTreeSet::from([
                            OsString::from(format!("{stem}.d")),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (fingerprints, BTreeSet::from([OsString::from(stem)])),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                ],
                vec![],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::new(
                    ErrorKind::InvalidData,
                    "fingerprint must be a real directory",
                ),
                frames,
            )
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn seed_symlink_fingerprint_entry_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            let admission = admission_fixture(hash);
            let workspace = admission.owned.path().to_path_buf();
            let deps = admission.donor.join("debug/deps");
            let fingerprints = admission.donor.join("debug/.fingerprint");
            let stem = format!("dependency-{hash:016x}");
            let library = deps.join(format!("lib{stem}.rlib"));
            let retained = admission.owned.path().join("retained-fingerprint");
            fs::rename(&admission.control, &retained).expect("retained fingerprint");
            symlink(&retained, &admission.control).expect("alias fingerprint");
            let donor = admission.owned.path().join("donor");
            let frames = seed_input_frames(
                vec![
                    admission.depinfo.clone(),
                    library,
                    retained.join("lib-dependency.json"),
                    retained.join("lib-dependency"),
                    admission.source.path().join("lib.rs"),
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([
                            OsString::from("donor"),
                            OsString::from("retained-fingerprint"),
                        ]),
                    ),
                    (donor.clone(), BTreeSet::from([OsString::from("debug")])),
                    (
                        donor.join("debug"),
                        BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
                    ),
                    (
                        deps,
                        BTreeSet::from([
                            OsString::from(format!("{stem}.d")),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (fingerprints, BTreeSet::from([OsString::from(stem)])),
                    (
                        retained.clone(),
                        BTreeSet::from([
                            OsString::from("lib-dependency"),
                            OsString::from("lib-dependency.json"),
                        ]),
                    ),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                ],
                vec![(admission.control.clone(), retained.clone())],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::new(
                    ErrorKind::InvalidData,
                    "fingerprint must be a real directory",
                ),
                frames,
            )
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn seed_absent_source_root_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            let mut admission = admission_fixture(hash);
            let workspace = admission.owned.path().to_path_buf();
            let deps = admission.donor.join("debug/deps");
            let fingerprints = admission.donor.join("debug/.fingerprint");
            let stem = format!("dependency-{hash:016x}");
            let library = deps.join(format!("lib{stem}.rlib"));
            admission.donor = admission.owned.path().join("missing-source");
            let donor = admission.owned.path().join("donor");
            let frames = seed_input_frames(
                vec![
                    admission.depinfo.clone(),
                    library,
                    admission.control.clone().join("lib-dependency.json"),
                    admission.control.clone().join("lib-dependency"),
                    admission.source.path().join("lib.rs"),
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([OsString::from("donor")]),
                    ),
                    (donor.clone(), BTreeSet::from([OsString::from("debug")])),
                    (
                        donor.join("debug"),
                        BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
                    ),
                    (
                        deps,
                        BTreeSet::from([
                            OsString::from(format!("{stem}.d")),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (fingerprints, BTreeSet::from([OsString::from(stem)])),
                    (
                        admission.control.clone(),
                        BTreeSet::from([
                            OsString::from("lib-dependency"),
                            OsString::from("lib-dependency.json"),
                        ]),
                    ),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                ],
                vec![],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::from_raw_os_error(Errno::NOENT.raw_os_error()),
                frames,
            )
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn seed_oversized_destination_name_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            let mut admission = admission_fixture(hash);
            let workspace = admission.owned.path().to_path_buf();
            let deps = admission.donor.join("debug/deps");
            let fingerprints = admission.donor.join("debug/.fingerprint");
            let stem = format!("dependency-{hash:016x}");
            let library = deps.join(format!("lib{stem}.rlib"));
            admission.worker = admission.owned.path().join("x".repeat(300));
            let donor = admission.owned.path().join("donor");
            let frames = seed_input_frames(
                vec![
                    admission.depinfo.clone(),
                    library,
                    admission.control.clone().join("lib-dependency.json"),
                    admission.control.clone().join("lib-dependency"),
                    admission.source.path().join("lib.rs"),
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([OsString::from("donor")]),
                    ),
                    (donor.clone(), BTreeSet::from([OsString::from("debug")])),
                    (
                        donor.join("debug"),
                        BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
                    ),
                    (
                        deps,
                        BTreeSet::from([
                            OsString::from(format!("{stem}.d")),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (fingerprints, BTreeSet::from([OsString::from(stem)])),
                    (
                        admission.control.clone(),
                        BTreeSet::from([
                            OsString::from("lib-dependency"),
                            OsString::from("lib-dependency.json"),
                        ]),
                    ),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                ],
                vec![],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::from_raw_os_error(Errno::NAMETOOLONG.raw_os_error()),
                frames,
            )
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn seed_oversized_library_name_fixture(
            hash: u64,
        ) -> SeedRefusalFixture {
            let mut admission = admission_fixture(hash);
            let stem = format!("dependency-{hash:016x}");
            let workspace = admission.owned.path().to_path_buf();
            let deps = admission.donor.join("debug/deps");
            let fingerprints = admission.donor.join("debug/.fingerprint");
            let library = deps.join(format!("lib{stem}.rlib"));
            let name = "n".repeat(236);
            let long_stem = format!("{name}-{hash:016x}");
            fs::remove_file(&admission.depinfo).expect("remove short depinfo");
            fs::remove_dir_all(&admission.control).expect("remove short fingerprint");
            admission.control = fingerprints.join(&long_stem);
            admission.depinfo = deps.join(format!("{long_stem}.d"));
            fs::create_dir_all(&admission.control).expect("long fingerprint");
            fs::write(
                admission.control.join(format!("lib-{name}.json")),
                b"{\"deps\":[]}",
            )
            .expect("long control");
            fs::write(
                admission.control.join(format!("lib-{name}")),
                b"0000000000000001",
            )
            .expect("long identity");
            fs::write(
                &admission.depinfo,
                fixture_depinfo(
                    &deps.join(&long_stem).display().to_string(),
                    &[admission.source.path().join("lib.rs").display().to_string()],
                ),
            )
            .expect("long depinfo");
            let donor = admission.owned.path().join("donor");
            let frames = seed_input_frames(
                vec![
                    admission.depinfo.clone(),
                    library,
                    admission.control.join(format!("lib-{name}.json")),
                    admission.control.join(format!("lib-{name}")),
                    admission.source.path().join("lib.rs"),
                ],
                vec![
                    (
                        admission.owned.path().to_path_buf(),
                        BTreeSet::from([OsString::from("donor")]),
                    ),
                    (donor.clone(), BTreeSet::from([OsString::from("debug")])),
                    (
                        donor.join("debug"),
                        BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
                    ),
                    (
                        deps,
                        BTreeSet::from([
                            OsString::from(format!("{long_stem}.d")),
                            OsString::from(format!("lib{stem}.rlib")),
                        ]),
                    ),
                    (fingerprints, BTreeSet::from([OsString::from(long_stem)])),
                    (
                        admission.control.clone(),
                        BTreeSet::from([
                            OsString::from(format!("lib-{name}.json")),
                            OsString::from(format!("lib-{name}")),
                        ]),
                    ),
                    (
                        admission.source.path().to_path_buf(),
                        BTreeSet::from([OsString::from("lib.rs")]),
                    ),
                ],
                vec![],
            );
            seed_refusal_fixture(
                admission,
                workspace,
                &Error::from_raw_os_error(Errno::NAMETOOLONG.raw_os_error()),
                frames,
            )
        }

        #[test]
        fn ignores_unrecognized_fingerprint_names() {
            let fixture = admission_fixture(HASH);
            for name in [
                "unrelated",
                "dependency-ddddddddddddddd",
                "dependency-gggggggggggggggg",
            ] {
                fs::create_dir_all(fixture.donor.join("debug/.fingerprint").join(name))
                    .expect("unrecognized fingerprint directory");
            }

            let mut frames = seed_admission_input_frames(
                &fixture,
                &fixture.donor,
                &[
                    OsString::from("lib-dependency"),
                    OsString::from("lib-dependency.json"),
                ],
                &[],
                &[
                    "unrelated",
                    "dependency-ddddddddddddddd",
                    "dependency-gggggggggggggggg",
                ],
            );
            frames.directories.extend([
                (
                    fixture.donor.join("debug/.fingerprint/unrelated"),
                    BTreeSet::from([]),
                ),
                (
                    fixture
                        .donor
                        .join("debug/.fingerprint/dependency-ddddddddddddddd"),
                    BTreeSet::from([]),
                ),
                (
                    fixture
                        .donor
                        .join("debug/.fingerprint/dependency-gggggggggggggggg"),
                    BTreeSet::from([]),
                ),
            ]);
            frames.directories.push((
                fixture.owned.path().to_path_buf(),
                BTreeSet::from([OsString::from("donor"), OsString::from("worker")]),
            ));
            let worker_frames = seed_worker_output_frames(&fixture);
            frames.files.extend(worker_frames.files);
            frames.directories.extend(worker_frames.directories);

            seed(
                &fixture.donor,
                &fixture.worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            )
            .expect("recognized unit survives unrelated fingerprints");

            let library = format!("debug/deps/libdependency-{HASH:016x}.rlib");
            assert_eq!(
                fs::read(fixture.worker.join(&library)).expect("private library"),
                b"dependency"
            );
            assert_eq!(
                fs::read(fixture.donor.join(library)).expect("unchanged donor"),
                b"dependency"
            );
            assert_eq!(
                fs::read_dir(fixture.worker.join("debug/.fingerprint"))
                    .expect("private fingerprint directory")
                    .count(),
                1
            );

            for frame in &frames.directories {
                let path = &frame.0;
                let expected_names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let observed_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("retained entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&observed_names, expected_names);
            }
            for frame in &frames.files {
                let path = &frame.0;
                let expected_bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                assert_eq!(
                    &fs::read(path).expect("retained file bytes"),
                    expected_bytes
                );
            }
        }

        #[test]
        fn refuses_missing_workspace_root_before_publication() {
            let fixture = admission_fixture(HASH);
            let workspace = fixture.owned.path().join("missing-workspace");
            let expected = fs::canonicalize(&workspace).expect_err("workspace absent");
            let depinfo = fs::read(&fixture.depinfo).expect("donor depinfo");

            let mut frames = seed_admission_input_frames(
                &fixture,
                &fixture.donor,
                &[
                    OsString::from("lib-dependency"),
                    OsString::from("lib-dependency.json"),
                ],
                &[],
                &[],
            );
            frames.directories.push((
                fixture.owned.path().to_path_buf(),
                BTreeSet::from([OsString::from("donor")]),
            ));

            let error = seed(
                &fixture.donor,
                &fixture.worker,
                &workspace,
                &[fixture.source.path().to_path_buf()],
            )
            .expect_err("workspace admission failure");

            assert_eq!(error.kind(), expected.kind());
            assert_eq!(error.to_string(), expected.to_string());
            assert_eq!(
                fs::read(&fixture.depinfo).expect("unchanged depinfo"),
                depinfo
            );
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no published target")
                    .kind(),
                ErrorKind::NotFound
            );

            for frame in &frames.directories {
                let path = &frame.0;
                let expected_names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let observed_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("retained entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&observed_names, expected_names);
            }
            for frame in &frames.files {
                let path = &frame.0;
                let expected_bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                assert_eq!(
                    &fs::read(path).expect("retained file bytes"),
                    expected_bytes
                );
            }
        }

        #[test]
        fn refuses_missing_destination_parent_before_publication() {
            let fixture = admission_fixture(HASH);
            let parent = fixture.owned.path().join("missing-parent");
            let worker = parent.join("worker");
            let expected = fs::canonicalize(&parent).expect_err("parent absent");
            let depinfo = fs::read(&fixture.depinfo).expect("donor depinfo");

            let mut frames = seed_admission_input_frames(
                &fixture,
                &fixture.donor,
                &[
                    OsString::from("lib-dependency"),
                    OsString::from("lib-dependency.json"),
                ],
                &[],
                &[],
            );
            frames.directories.push((
                fixture.owned.path().to_path_buf(),
                BTreeSet::from([OsString::from("donor")]),
            ));

            let error = seed(
                &fixture.donor,
                &worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            )
            .expect_err("destination parent admission failure");

            assert_eq!(error.kind(), expected.kind());
            assert_eq!(error.to_string(), expected.to_string());
            assert_eq!(
                fs::read(&fixture.depinfo).expect("unchanged depinfo"),
                depinfo
            );
            assert_eq!(
                fs::symlink_metadata(parent)
                    .expect_err("parent remains absent")
                    .kind(),
                ErrorKind::NotFound
            );

            for frame in &frames.directories {
                let path = &frame.0;
                let expected_names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let observed_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("retained entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&observed_names, expected_names);
            }
            for frame in &frames.files {
                let path = &frame.0;
                let expected_bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                assert_eq!(
                    &fs::read(path).expect("retained file bytes"),
                    expected_bytes
                );
            }
        }

        #[test]
        fn refuses_non_library_unit_without_json_control() {
            let fixture = admission_fixture(HASH);
            let identity = fixture.control.join("lib-dependency");
            let retained = fs::read(&identity).expect("unit identity");
            fs::rename(&identity, fixture.control.join("test-lib-dependency"))
                .expect("workspace identity");
            fs::remove_file(fixture.control.join("lib-dependency.json"))
                .expect("missing JSON control");
            let depinfo = fs::read(&fixture.depinfo).expect("donor depinfo");

            let mut frames = seed_admission_input_frames(
                &fixture,
                &fixture.donor,
                &[OsString::from("test-lib-dependency")],
                &[],
                &[],
            );
            frames.directories.push((
                fixture.owned.path().to_path_buf(),
                BTreeSet::from([OsString::from("donor")]),
            ));

            let error = seed(&fixture.donor, &fixture.worker, fixture.source.path(), &[])
                .expect_err("unknown workspace unit control");

            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "unknown non-library unit control");
            assert_eq!(
                fs::read(fixture.control.join("test-lib-dependency")).expect("unchanged identity"),
                retained
            );
            assert_eq!(
                fs::read(&fixture.depinfo).expect("unchanged depinfo"),
                depinfo
            );
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no published target")
                    .kind(),
                ErrorKind::NotFound
            );

            for frame in &frames.directories {
                let path = &frame.0;
                let expected_names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let observed_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("retained entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&observed_names, expected_names);
            }
            for frame in &frames.files {
                let path = &frame.0;
                let expected_bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                assert_eq!(
                    &fs::read(path).expect("retained file bytes"),
                    expected_bytes
                );
            }
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn refuses_non_unicode_non_library_control_name() {
            let fixture = admission_fixture(HASH);
            let unknown = fixture
                .control
                .join(OsString::from_vec(b"test-lib-\xff.json".to_vec()));
            let json = fs::read(fixture.control.join("lib-dependency.json"))
                .expect("donor dependency graph");
            fs::rename(fixture.control.join("lib-dependency.json"), &unknown)
                .expect("non-Unicode workspace control");
            fs::rename(
                fixture.control.join("lib-dependency"),
                fixture.control.join("test-lib-dependency"),
            )
            .expect("workspace identity");

            let mut frames = seed_admission_input_frames(
                &fixture,
                &fixture.donor,
                &[
                    OsString::from_vec(b"test-lib-\xff.json".to_vec()),
                    OsString::from("test-lib-dependency"),
                ],
                &[],
                &[],
            );
            frames.directories.push((
                fixture.owned.path().to_path_buf(),
                BTreeSet::from([OsString::from("donor")]),
            ));

            let error = seed(&fixture.donor, &fixture.worker, fixture.source.path(), &[])
                .expect_err("unknown workspace unit name");

            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "unknown non-library unit control");
            assert_eq!(fs::read(unknown).expect("unchanged control"), json);
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no published target")
                    .kind(),
                ErrorKind::NotFound
            );

            for frame in &frames.directories {
                let path = &frame.0;
                let expected_names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let observed_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("retained entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&observed_names, expected_names);
            }
            for frame in &frames.files {
                let path = &frame.0;
                let expected_bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                assert_eq!(
                    &fs::read(path).expect("retained file bytes"),
                    expected_bytes
                );
            }
        }

        #[test]
        fn refuses_non_library_unit_with_malformed_dependency_graph() {
            let fixture = admission_fixture(HASH);
            let json = fixture.control.join("test-lib-dependency.json");
            let malformed = b"{\"deps\":[[1,\"dependency\",false]]}";
            fs::rename(fixture.control.join("lib-dependency.json"), &json)
                .expect("workspace dependency graph");
            fs::write(&json, malformed).expect("malformed dependency tuple");
            fs::rename(
                fixture.control.join("lib-dependency"),
                fixture.control.join("test-lib-dependency"),
            )
            .expect("workspace identity");

            let mut frames = seed_admission_input_frames(
                &fixture,
                &fixture.donor,
                &[
                    OsString::from("test-lib-dependency"),
                    OsString::from("test-lib-dependency.json"),
                ],
                &[],
                &[],
            );
            frames.directories.push((
                fixture.owned.path().to_path_buf(),
                BTreeSet::from([OsString::from("donor")]),
            ));

            let error = seed(&fixture.donor, &fixture.worker, fixture.source.path(), &[])
                .expect_err("unknown workspace dependency shape");

            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "unknown Cargo dependency shape");
            assert_eq!(fs::read(json).expect("unchanged control"), malformed);
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no published target")
                    .kind(),
                ErrorKind::NotFound
            );

            for frame in &frames.directories {
                let path = &frame.0;
                let expected_names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let observed_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("retained entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&observed_names, expected_names);
            }
            for frame in &frames.files {
                let path = &frame.0;
                let expected_bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                assert_eq!(
                    &fs::read(path).expect("retained file bytes"),
                    expected_bytes
                );
            }
        }

        #[test]
        fn refuses_non_library_unit_with_malformed_depinfo() {
            let fixture = admission_fixture(HASH);
            for suffix in ["", ".json"] {
                fs::rename(
                    fixture.control.join(format!("lib-dependency{suffix}")),
                    fixture.control.join(format!("test-lib-dependency{suffix}")),
                )
                .expect("workspace control");
            }
            let malformed = b"missing-rule-delimiter";
            fs::write(&fixture.depinfo, malformed).expect("malformed depinfo");

            let mut frames = seed_admission_input_frames(
                &fixture,
                &fixture.donor,
                &[
                    OsString::from("test-lib-dependency"),
                    OsString::from("test-lib-dependency.json"),
                ],
                &[],
                &[],
            );
            frames.directories.push((
                fixture.owned.path().to_path_buf(),
                BTreeSet::from([OsString::from("donor")]),
            ));

            let error = seed(&fixture.donor, &fixture.worker, fixture.source.path(), &[])
                .expect_err("unknown workspace source authority");

            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "missing rule delimiter");
            assert_eq!(
                fs::read(&fixture.depinfo).expect("unchanged depinfo"),
                malformed
            );
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no published target")
                    .kind(),
                ErrorKind::NotFound
            );

            for frame in &frames.directories {
                let path = &frame.0;
                let expected_names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let observed_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("retained entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&observed_names, expected_names);
            }
            for frame in &frames.files {
                let path = &frame.0;
                let expected_bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                assert_eq!(
                    &fs::read(path).expect("retained file bytes"),
                    expected_bytes
                );
            }
        }

        #[test]
        fn refuses_non_unicode_unit_identity() {
            let fixture = admission_fixture(HASH);
            let identity = fixture.control.join("lib-dependency");
            let mut malformed = [b'0'; 16];
            *malformed.last_mut().expect("last fingerprint byte") = 0xff;
            fs::write(&identity, malformed).expect("non-Unicode fingerprint");
            let depinfo = fs::read(&fixture.depinfo).expect("donor depinfo");

            let mut frames = seed_admission_input_frames(
                &fixture,
                &fixture.donor,
                &[
                    OsString::from("lib-dependency"),
                    OsString::from("lib-dependency.json"),
                ],
                &[],
                &[],
            );
            frames.directories.push((
                fixture.owned.path().to_path_buf(),
                BTreeSet::from([OsString::from("donor")]),
            ));

            let error = seed(
                &fixture.donor,
                &fixture.worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            )
            .expect_err("non-Unicode unit fingerprint");

            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "non-Unicode Cargo unit fingerprint");
            assert_eq!(fs::read(identity).expect("unchanged identity"), malformed);
            assert_eq!(
                fs::read(&fixture.depinfo).expect("unchanged depinfo"),
                depinfo
            );
            assert_eq!(
                fs::read(
                    fixture
                        .donor
                        .join(format!("debug/deps/libdependency-{HASH:016x}.rlib"))
                )
                .expect("unchanged donor artifact"),
                b"dependency"
            );
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no published target")
                    .kind(),
                ErrorKind::NotFound
            );

            for frame in &frames.directories {
                let path = &frame.0;
                let expected_names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let observed_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("retained entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&observed_names, expected_names);
            }
            for frame in &frames.files {
                let path = &frame.0;
                let expected_bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                assert_eq!(
                    &fs::read(path).expect("retained file bytes"),
                    expected_bytes
                );
            }
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn refuses_non_unicode_canonical_donor_path() {
            let fixture = admission_fixture(HASH);
            let donor = fixture
                .owned
                .path()
                .join(OsString::from_vec(b"donor-\xff".to_vec()));
            fs::rename(&fixture.donor, &donor).expect("non-Unicode donor root");
            let depinfo = donor.join(format!("debug/deps/dependency-{HASH:016x}.d"));
            let retained = fs::read(&depinfo).expect("donor depinfo");

            let mut frames = seed_admission_input_frames(
                &fixture,
                &donor,
                &[
                    OsString::from("lib-dependency"),
                    OsString::from("lib-dependency.json"),
                ],
                &[],
                &[],
            );
            frames.directories.push((
                fixture.owned.path().to_path_buf(),
                BTreeSet::from([OsString::from_vec(b"donor-\xff".to_vec())]),
            ));

            let error = seed(
                &donor,
                &fixture.worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            )
            .expect_err("non-Unicode canonical donor spelling");

            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "non-Unicode seed path");
            assert_eq!(fs::read(depinfo).expect("unchanged depinfo"), retained);
            assert_eq!(
                fs::read(donor.join(format!("debug/deps/libdependency-{HASH:016x}.rlib")))
                    .expect("unchanged donor artifact"),
                b"dependency"
            );
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no published target")
                    .kind(),
                ErrorKind::NotFound
            );

            for frame in &frames.directories {
                let path = &frame.0;
                let expected_names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let observed_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("retained entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&observed_names, expected_names);
            }
            for frame in &frames.files {
                let path = &frame.0;
                let expected_bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                assert_eq!(
                    &fs::read(path).expect("retained file bytes"),
                    expected_bytes
                );
            }
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn refuses_non_unicode_logical_donor_path() {
            let fixture = admission_fixture(HASH);
            let alias = fixture
                .owned
                .path()
                .join(OsString::from_vec(b"alias-\xff".to_vec()));
            symlink(fixture.owned.path(), &alias).expect("non-Unicode ancestor alias");
            let donor = alias.join("donor");
            let depinfo = fs::read(&fixture.depinfo).expect("donor depinfo");

            let mut frames = seed_admission_input_frames(
                &fixture,
                &fixture.donor,
                &[
                    OsString::from("lib-dependency"),
                    OsString::from("lib-dependency.json"),
                ],
                &[],
                &[],
            );
            frames.directories.push((
                fixture.owned.path().to_path_buf(),
                BTreeSet::from([
                    OsString::from("donor"),
                    OsString::from_vec(b"alias-\xff".to_vec()),
                ]),
            ));
            frames
                .links
                .push((alias.clone(), fixture.owned.path().to_path_buf()));

            let error = seed(
                &donor,
                &fixture.worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            )
            .expect_err("non-Unicode logical donor spelling");

            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "non-Unicode seed path");
            assert_eq!(
                fs::read(&fixture.depinfo).expect("unchanged depinfo"),
                depinfo
            );
            assert_eq!(
                fs::read_link(alias).expect("unchanged alias"),
                fixture.owned.path()
            );
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no published target")
                    .kind(),
                ErrorKind::NotFound
            );

            for frame in &frames.directories {
                let path = &frame.0;
                let expected_names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let observed_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("retained entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&observed_names, expected_names);
            }
            for frame in &frames.files {
                let path = &frame.0;
                let expected_bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                assert_eq!(
                    &fs::read(path).expect("retained file bytes"),
                    expected_bytes
                );
            }
            for frame in &frames.links {
                let path = &frame.0;
                let expected_target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                assert_eq!(
                    &fs::read_link(path).expect("retained link target"),
                    expected_target
                );
            }
        }

        #[test]
        fn refuses_non_library_unit_with_invalid_identity() {
            let fixture = admission_fixture(HASH);
            for suffix in ["", ".json"] {
                fs::rename(
                    fixture.control.join(format!("lib-dependency{suffix}")),
                    fixture.control.join(format!("test-lib-dependency{suffix}")),
                )
                .expect("workspace control");
            }
            let identity = fixture.control.join("test-lib-dependency");
            let malformed = b"000000000000000";
            fs::write(&identity, malformed).expect("short workspace fingerprint");

            let mut frames = seed_admission_input_frames(
                &fixture,
                &fixture.donor,
                &[
                    OsString::from("test-lib-dependency"),
                    OsString::from("test-lib-dependency.json"),
                ],
                &[],
                &[],
            );
            frames.directories.push((
                fixture.owned.path().to_path_buf(),
                BTreeSet::from([OsString::from("donor")]),
            ));

            let error = seed(&fixture.donor, &fixture.worker, fixture.source.path(), &[])
                .expect_err("invalid excluded unit identity");

            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "unknown Cargo fingerprint encoding");
            assert_eq!(fs::read(identity).expect("unchanged identity"), malformed);
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no published target")
                    .kind(),
                ErrorKind::NotFound
            );

            for frame in &frames.directories {
                let path = &frame.0;
                let expected_names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let observed_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("retained entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&observed_names, expected_names);
            }
            for frame in &frames.files {
                let path = &frame.0;
                let expected_bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                assert_eq!(
                    &fs::read(path).expect("retained file bytes"),
                    expected_bytes
                );
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_dependency_container_symlink_loop() {
            let fixture = admission_fixture(HASH);
            let deps = fixture.donor.join("debug/deps");
            fs::remove_dir_all(&deps).expect("replace dependency container");
            symlink("deps", &deps).expect("self-referential dependency container");
            let expected = fs::metadata(&deps).expect_err("dependency traversal loop");
            let control = fixture.control.join("lib-dependency.json");
            let retained = fs::read(&control).expect("donor control");

            let mut frames = seed_donor_input_frames(&fixture.donor, fixture.source.path());
            frames.directories.push((
                fixture.owned.path().to_path_buf(),
                BTreeSet::from([OsString::from("donor")]),
            ));
            let stem = format!("dependency-{HASH:016x}");
            let controls = seed_input_frames(
                vec![
                    fixture.control.join("lib-dependency"),
                    fixture.control.join("lib-dependency.json"),
                ],
                vec![
                    (
                        fixture.donor.join("debug/.fingerprint"),
                        BTreeSet::from([OsString::from(stem)]),
                    ),
                    (
                        fixture.control.clone(),
                        BTreeSet::from([
                            OsString::from("lib-dependency"),
                            OsString::from("lib-dependency.json"),
                        ]),
                    ),
                ],
                vec![],
            );
            frames.files.extend(controls.files);
            frames.directories.extend(controls.directories);
            frames.links.push((deps.clone(), PathBuf::from("deps")));
            frames.directories.push((
                fixture.donor.join("debug"),
                BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
            ));

            let error = seed(
                &fixture.donor,
                &fixture.worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            )
            .expect_err("dependency container lookup failure");

            assert_eq!(error.kind(), expected.kind());
            assert_eq!(error.raw_os_error(), expected.raw_os_error());
            assert_eq!(fs::read(control).expect("unchanged control"), retained);
            assert_eq!(
                fs::read_link(deps).expect("unchanged link"),
                Path::new("deps")
            );
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no published target")
                    .kind(),
                ErrorKind::NotFound
            );

            for frame in &frames.directories {
                let path = &frame.0;
                let expected_names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let observed_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("retained entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&observed_names, expected_names);
            }
            for frame in &frames.files {
                let path = &frame.0;
                let expected_bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                assert_eq!(
                    &fs::read(path).expect("retained file bytes"),
                    expected_bytes
                );
            }
            for frame in &frames.links {
                let path = &frame.0;
                let expected_target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                assert_eq!(
                    &fs::read_link(path).expect("retained link target"),
                    expected_target
                );
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_fingerprint_container_symlink_loop() {
            let fixture = admission_fixture(HASH);
            let fingerprints = fixture.donor.join("debug/.fingerprint");
            fs::remove_dir_all(&fingerprints).expect("replace fingerprint container");
            symlink(".fingerprint", &fingerprints).expect("self-referential fingerprint container");
            let expected = fs::metadata(&fingerprints).expect_err("fingerprint traversal loop");
            let retained = fs::read(&fixture.depinfo).expect("donor depinfo");

            let mut frames = seed_donor_input_frames(&fixture.donor, fixture.source.path());
            frames.directories.push((
                fixture.owned.path().to_path_buf(),
                BTreeSet::from([OsString::from("donor")]),
            ));
            let stem = format!("dependency-{HASH:016x}");
            let payloads = seed_input_frames(
                vec![
                    fixture.depinfo.clone(),
                    fixture.donor.join(format!("debug/deps/lib{stem}.rlib")),
                ],
                vec![(
                    fixture.donor.join("debug/deps"),
                    BTreeSet::from([
                        OsString::from(format!("{stem}.d")),
                        OsString::from(format!("lib{stem}.rlib")),
                    ]),
                )],
                vec![],
            );
            frames.files.extend(payloads.files);
            frames.directories.extend(payloads.directories);
            frames
                .links
                .push((fingerprints.clone(), PathBuf::from(".fingerprint")));
            frames.directories.push((
                fixture.donor.join("debug"),
                BTreeSet::from([OsString::from("deps"), OsString::from(".fingerprint")]),
            ));

            let error = seed(
                &fixture.donor,
                &fixture.worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            )
            .expect_err("fingerprint container lookup failure");

            assert_eq!(error.kind(), expected.kind());
            assert_eq!(error.raw_os_error(), expected.raw_os_error());
            assert_eq!(
                fs::read(&fixture.depinfo).expect("unchanged depinfo"),
                retained
            );
            assert_eq!(
                fs::read_link(fingerprints).expect("unchanged link"),
                Path::new(".fingerprint")
            );
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no published target")
                    .kind(),
                ErrorKind::NotFound
            );

            for frame in &frames.directories {
                let path = &frame.0;
                let expected_names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let observed_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("retained entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&observed_names, expected_names);
            }
            for frame in &frames.files {
                let path = &frame.0;
                let expected_bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                assert_eq!(
                    &fs::read(path).expect("retained file bytes"),
                    expected_bytes
                );
            }
            for frame in &frames.links {
                let path = &frame.0;
                let expected_target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                assert_eq!(
                    &fs::read_link(path).expect("retained link target"),
                    expected_target
                );
            }
        }

        #[test]
        fn ignores_modern_unit_without_output_container() {
            let fixture = copies_bound_modern_dependency_fixture();
            let unit = fixture.donor.join("debug/build/package/000000000000abcd");
            fs::remove_dir_all(unit.join("out")).expect("missing modern output container");
            let identity = unit.join("fingerprint/lib-dependency");
            let retained = fs::read(&identity).expect("donor identity");

            let mut frames = seed_donor_input_frames(
                &fixture.donor,
                fixture
                    .immutable
                    .first()
                    .expect("captured immutable source"),
            );
            frames.directories.push((
                fixture.root.clone(),
                BTreeSet::from([OsString::from("donor")]),
            ));
            let unit_inputs = seed_input_frames(
                vec![
                    unit.join("fingerprint/lib-dependency"),
                    unit.join("fingerprint/lib-dependency.json"),
                ],
                vec![
                    (
                        fixture.donor.join("debug"),
                        BTreeSet::from([OsString::from(".fingerprint"), OsString::from("build")]),
                    ),
                    (fixture.donor.join("debug/.fingerprint"), BTreeSet::from([])),
                    (
                        fixture.donor.join("debug/build"),
                        BTreeSet::from([OsString::from("package")]),
                    ),
                    (
                        fixture.donor.join("debug/build/package"),
                        BTreeSet::from([OsString::from("000000000000abcd")]),
                    ),
                    (
                        unit.clone(),
                        BTreeSet::from([OsString::from("fingerprint")]),
                    ),
                    (
                        unit.join("fingerprint"),
                        BTreeSet::from([
                            OsString::from("lib-dependency"),
                            OsString::from("lib-dependency.json"),
                        ]),
                    ),
                ],
                vec![],
            );
            frames.files.extend(unit_inputs.files);
            frames.directories.extend(unit_inputs.directories);

            let error = seed(
                &fixture.donor,
                &fixture.destination,
                &fixture.root,
                &fixture.immutable,
            )
            .expect_err("incomplete modern unit remains cold");

            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "no relocatable dependency units");
            assert_eq!(fs::read(identity).expect("unchanged identity"), retained);
            assert_eq!(
                fs::symlink_metadata(&fixture.destination)
                    .expect_err("no published target")
                    .kind(),
                ErrorKind::NotFound
            );

            for frame in &frames.directories {
                let path = &frame.0;
                let expected_names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let observed_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("retained entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&observed_names, expected_names);
            }
            for frame in &frames.files {
                let path = &frame.0;
                let expected_bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                assert_eq!(
                    &fs::read(path).expect("retained file bytes"),
                    expected_bytes
                );
            }
        }

        #[test]
        fn ignores_modern_unit_without_fingerprint_container() {
            let fixture = copies_bound_modern_dependency_fixture();
            let unit = fixture.donor.join("debug/build/package/000000000000abcd");
            fs::remove_dir_all(unit.join("fingerprint"))
                .expect("missing modern fingerprint container");
            let depinfo = unit.join("out/dependency-000000000000abcd.d");
            let retained = fs::read(&depinfo).expect("donor depinfo");

            let mut frames = seed_donor_input_frames(
                &fixture.donor,
                fixture
                    .immutable
                    .first()
                    .expect("captured immutable source"),
            );
            frames.directories.push((
                fixture.root.clone(),
                BTreeSet::from([OsString::from("donor")]),
            ));
            let unit_inputs = seed_input_frames(
                vec![
                    unit.join("out/dependency-000000000000abcd.d"),
                    unit.join("out/libdependency-000000000000abcd.rlib"),
                ],
                vec![
                    (
                        fixture.donor.join("debug"),
                        BTreeSet::from([OsString::from(".fingerprint"), OsString::from("build")]),
                    ),
                    (fixture.donor.join("debug/.fingerprint"), BTreeSet::from([])),
                    (
                        fixture.donor.join("debug/build"),
                        BTreeSet::from([OsString::from("package")]),
                    ),
                    (
                        fixture.donor.join("debug/build/package"),
                        BTreeSet::from([OsString::from("000000000000abcd")]),
                    ),
                    (unit.clone(), BTreeSet::from([OsString::from("out")])),
                    (
                        unit.join("out"),
                        BTreeSet::from([
                            OsString::from("dependency-000000000000abcd.d"),
                            OsString::from("libdependency-000000000000abcd.rlib"),
                        ]),
                    ),
                ],
                vec![],
            );
            frames.files.extend(unit_inputs.files);
            frames.directories.extend(unit_inputs.directories);

            let error = seed(
                &fixture.donor,
                &fixture.destination,
                &fixture.root,
                &fixture.immutable,
            )
            .expect_err("incomplete modern unit remains cold");

            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "no relocatable dependency units");
            assert_eq!(fs::read(depinfo).expect("unchanged depinfo"), retained);
            assert_eq!(
                fs::symlink_metadata(&fixture.destination)
                    .expect_err("no published target")
                    .kind(),
                ErrorKind::NotFound
            );

            for frame in &frames.directories {
                let path = &frame.0;
                let expected_names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let observed_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("retained entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&observed_names, expected_names);
            }
            for frame in &frames.files {
                let path = &frame.0;
                let expected_bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                assert_eq!(
                    &fs::read(path).expect("retained file bytes"),
                    expected_bytes
                );
            }
        }

        #[test]
        fn ignores_regular_file_build_container() {
            let fixture = admission_fixture(HASH);
            let build = fixture.donor.join("debug/build");
            fs::write(&build, b"unrelated build entry").expect("file build container");

            let mut frames = seed_admission_input_frames(
                &fixture,
                &fixture.donor,
                &[
                    OsString::from("lib-dependency"),
                    OsString::from("lib-dependency.json"),
                ],
                &["build"],
                &[],
            );
            frames
                .files
                .push((build.clone(), b"unrelated build entry".to_vec()));
            frames.directories.push((
                fixture.owned.path().to_path_buf(),
                BTreeSet::from([OsString::from("donor"), OsString::from("worker")]),
            ));
            let worker_frames = seed_worker_output_frames(&fixture);
            frames.files.extend(worker_frames.files);
            frames.directories.extend(worker_frames.directories);

            seed(
                &fixture.donor,
                &fixture.worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            )
            .expect("legacy unit survives unrelated build entry");

            assert_eq!(
                fs::read(build).expect("unchanged donor entry"),
                b"unrelated build entry"
            );
            assert_eq!(
                fs::read(
                    fixture
                        .worker
                        .join(format!("debug/deps/libdependency-{HASH:016x}.rlib"))
                )
                .expect("private library"),
                b"dependency"
            );
            assert_eq!(
                fs::symlink_metadata(fixture.worker.join("debug/build"))
                    .expect_err("unrelated entry not copied")
                    .kind(),
                ErrorKind::NotFound
            );

            for frame in &frames.directories {
                let path = &frame.0;
                let expected_names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let observed_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("retained entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&observed_names, expected_names);
            }
            for frame in &frames.files {
                let path = &frame.0;
                let expected_bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                assert_eq!(
                    &fs::read(path).expect("retained file bytes"),
                    expected_bytes
                );
            }
        }

        #[test]
        fn ignores_unrecognized_modern_package_entries() {
            let fixture = admission_fixture(HASH);
            let build = fixture.donor.join("debug/build");
            fs::create_dir_all(build.join("package/invalid-hash"))
                .expect("unrecognized modern unit directory");
            fs::write(build.join("package-file"), b"package entry").expect("package file");
            fs::write(build.join("package/unit-file"), b"unit entry").expect("unit file");

            let mut frames = seed_admission_input_frames(
                &fixture,
                &fixture.donor,
                &[
                    OsString::from("lib-dependency"),
                    OsString::from("lib-dependency.json"),
                ],
                &["build"],
                &[],
            );
            frames.files.extend([
                (build.join("package-file"), b"package entry".to_vec()),
                (build.join("package/unit-file"), b"unit entry".to_vec()),
            ]);
            frames.directories.extend([
                (
                    build.clone(),
                    BTreeSet::from([OsString::from("package"), OsString::from("package-file")]),
                ),
                (
                    build.join("package"),
                    BTreeSet::from([OsString::from("invalid-hash"), OsString::from("unit-file")]),
                ),
                (build.join("package/invalid-hash"), BTreeSet::from([])),
            ]);
            frames.directories.push((
                fixture.owned.path().to_path_buf(),
                BTreeSet::from([OsString::from("donor"), OsString::from("worker")]),
            ));
            let worker_frames = seed_worker_output_frames(&fixture);
            frames.files.extend(worker_frames.files);
            frames.directories.extend(worker_frames.directories);

            seed(
                &fixture.donor,
                &fixture.worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            )
            .expect("legacy unit survives unrelated modern entries");

            assert_eq!(
                fs::read(build.join("package-file")).expect("unchanged package entry"),
                b"package entry"
            );
            assert_eq!(
                fs::read(build.join("package/unit-file")).expect("unchanged unit entry"),
                b"unit entry"
            );
            assert_eq!(
                fs::read(
                    fixture
                        .worker
                        .join(format!("debug/deps/libdependency-{HASH:016x}.rlib"))
                )
                .expect("private library"),
                b"dependency"
            );
            assert_eq!(
                fs::symlink_metadata(fixture.worker.join("debug/build"))
                    .expect_err("unrelated entries not copied")
                    .kind(),
                ErrorKind::NotFound
            );

            for frame in &frames.directories {
                let path = &frame.0;
                let expected_names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let observed_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("retained entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&observed_names, expected_names);
            }
            for frame in &frames.files {
                let path = &frame.0;
                let expected_bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                assert_eq!(
                    &fs::read(path).expect("retained file bytes"),
                    expected_bytes
                );
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_destination_without_parent_without_input_changes() {
            let fixture = seed_destination_without_parent_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_destination_without_name_without_input_changes() {
            let fixture = seed_destination_without_name_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_file_source_root_without_input_changes() {
            let fixture = seed_file_source_root_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_file_workspace_root_without_input_changes() {
            let fixture = seed_file_workspace_root_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_source_root_with_space_without_input_changes() {
            let fixture = seed_source_root_with_space_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_source_root_with_colon_without_input_changes() {
            let fixture = seed_source_root_with_colon_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_source_root_with_backslash_without_input_changes() {
            let fixture = seed_source_root_with_backslash_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_ancestor_destination_without_input_changes() {
            let fixture = seed_ancestor_destination_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_descendant_destination_without_input_changes() {
            let fixture = seed_descendant_destination_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_absent_dependency_container_without_input_changes() {
            let fixture = seed_absent_dependency_container_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_absent_fingerprint_container_without_input_changes() {
            let fixture = seed_absent_fingerprint_container_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_file_dependency_container_without_input_changes() {
            let fixture = seed_file_dependency_container_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_symlink_dependency_container_without_input_changes() {
            let fixture = seed_symlink_dependency_container_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_file_fingerprint_container_without_input_changes() {
            let fixture = seed_file_fingerprint_container_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_symlink_fingerprint_container_without_input_changes() {
            let fixture = seed_symlink_fingerprint_container_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn refuses_non_unicode_depinfo_name_without_input_changes() {
            let fixture = seed_non_unicode_depinfo_name_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_depinfo_without_hash_separator_without_input_changes() {
            let fixture = seed_depinfo_without_hash_separator_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_short_depinfo_hash_without_input_changes() {
            let fixture = seed_short_depinfo_hash_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_non_hex_depinfo_hash_without_input_changes() {
            let fixture = seed_non_hex_depinfo_hash_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_duplicate_unit_hash_without_input_changes() {
            let fixture = seed_duplicate_unit_hash_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_malformed_fingerprint_json_without_input_changes() {
            let fixture = seed_malformed_fingerprint_json_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_non_array_dependency_graph_without_input_changes() {
            let fixture = seed_non_array_dependency_graph_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_short_unit_identity_without_input_changes() {
            let fixture = seed_short_unit_identity_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_non_hex_unit_identity_without_input_changes() {
            let fixture = seed_non_hex_unit_identity_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_dynamic_library_sibling_without_input_changes() {
            let fixture = seed_dynamic_library_sibling_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_absent_library_payloads_without_input_changes() {
            let fixture = seed_absent_library_payloads_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_directory_library_payload_without_input_changes() {
            let fixture = seed_directory_library_payload_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_unknown_control_name_without_input_changes() {
            let fixture = seed_unknown_control_name_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn refuses_non_unicode_control_name_without_input_changes() {
            let fixture = seed_non_unicode_control_name_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_directory_optional_control_without_input_changes() {
            let fixture = seed_directory_optional_control_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_unsupported_target_directory_name_without_input_changes() {
            let fixture = seed_unsupported_target_directory_name_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_file_fingerprint_entry_without_input_changes() {
            let fixture = seed_file_fingerprint_entry_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_symlink_fingerprint_entry_without_input_changes() {
            let fixture = seed_symlink_fingerprint_entry_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_absent_source_root_without_input_changes() {
            let fixture = seed_absent_source_root_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_oversized_destination_name_without_input_changes() {
            let fixture = seed_oversized_destination_name_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_oversized_library_name_without_input_changes() {
            let fixture = seed_oversized_library_name_fixture(HASH);

            let result = seed(
                &fixture.admission.donor,
                &fixture.admission.worker,
                &fixture.workspace,
                &[fixture.admission.source.path().to_path_buf()],
            );

            let error = result.expect_err("specific public seed refusal");
            assert_eq!(error.kind(), fixture.expected_kind);
            assert_eq!(error.to_string(), fixture.expected_error);
            for frame in &fixture.frames.directories {
                let path = &frame.0;
                let names = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained directory kind")
                        .is_dir()
                );
                let actual_names = fs::read_dir(path)
                    .expect("retained directory")
                    .map(|entry| entry.expect("entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(&actual_names, names);
            }
            for frame in &fixture.frames.files {
                let path = &frame.0;
                let bytes = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained file kind")
                        .is_file()
                );
                let actual_bytes = fs::read(path).expect("retained file bytes");
                assert_eq!(&actual_bytes, bytes);
            }
            for frame in &fixture.frames.links {
                let path = &frame.0;
                let target = &frame.1;
                assert!(
                    fs::symlink_metadata(path)
                        .expect("retained link kind")
                        .is_symlink()
                );
                let actual_target = fs::read_link(path).expect("retained link target");
                assert_eq!(&actual_target, target);
            }
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn directory_depinfo_read_fixture() -> DepinfoReadFixture {
            let admission = admission_fixture(HASH);
            fs::rename(
                &admission.depinfo,
                admission.owned.path().join("retained-depinfo"),
            )
            .expect("retain valid depinfo bytes");
            fs::create_dir_all(&admission.depinfo).expect("directory depinfo");
            DepinfoReadFixture {
                admission,
                kind: (false, true, false),
                link: Err(ErrorKind::InvalidInput),
                contents: Ok(BTreeSet::new()),
            }
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn depinfo_read_frame(
            fixture: &AdmissionFixture,
        ) -> DepinfoReadFrame {
            let files = [
                fixture.control.join("lib-dependency.json"),
                fixture.control.join("lib-dependency"),
                fixture
                    .donor
                    .join(format!("debug/deps/libdependency-{HASH:016x}.rlib")),
                fixture.source.path().join("lib.rs"),
                fixture.owned.path().join("retained-depinfo"),
            ]
            .map(|path| {
                let bytes = fs::read(&path).expect("arranged regular input bytes");
                (path, bytes)
            })
            .to_vec();
            // Filesystem directory entry order is unspecified; every name remains exact.
            let directories = [
                (
                    fixture.owned.path().to_path_buf(),
                    vec!["donor".to_owned(), "retained-depinfo".to_owned()],
                ),
                (fixture.donor.clone(), vec!["debug".to_owned()]),
                (
                    fixture.donor.join("debug"),
                    vec![".fingerprint".to_owned(), "deps".to_owned()],
                ),
                (
                    fixture.donor.join("debug/.fingerprint"),
                    vec![format!("dependency-{HASH:016x}")],
                ),
                (
                    fixture.control.clone(),
                    vec![
                        "lib-dependency".to_owned(),
                        "lib-dependency.json".to_owned(),
                    ],
                ),
                (
                    fixture.donor.join("debug/deps"),
                    vec![
                        format!("dependency-{HASH:016x}.d"),
                        format!("libdependency-{HASH:016x}.rlib"),
                    ],
                ),
                (
                    fixture.source.path().to_path_buf(),
                    vec!["lib.rs".to_owned()],
                ),
            ]
            .map(|(path, names)| (path, names.into_iter().map(OsString::from).collect()))
            .to_vec();
            DepinfoReadFrame { directories, files }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_directory_depinfo_before_parsing() {
            let fixture = directory_depinfo_read_fixture();
            let admission = &fixture.admission;
            let frame = depinfo_read_frame(admission);
            let allowed = [admission.source.path().to_path_buf()];

            let result = seed(
                &admission.donor,
                &admission.worker,
                admission.owned.path(),
                &allowed,
            );

            let error = result.expect_err("directory depinfo must refuse before parsing");
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "control must be a regular file");
            assert_eq!(
                fs::symlink_metadata(&admission.worker)
                    .expect_err("no private target")
                    .kind(),
                ErrorKind::NotFound
            );
            let metadata = fs::symlink_metadata(&admission.depinfo).expect("depinfo kind retained");
            assert_eq!(
                (
                    metadata.is_file(),
                    metadata.is_dir(),
                    metadata.file_type().is_symlink()
                ),
                fixture.kind
            );
            let link = fs::read_link(&admission.depinfo).map_err(|link_error| link_error.kind());
            assert_eq!(link, fixture.link);
            let contents = fs::read_dir(&admission.depinfo)
                .map(|entries| {
                    entries
                        .map(|entry| entry.expect("depinfo entry").file_name())
                        .collect::<BTreeSet<_>>()
                })
                .map_err(|directory_error| directory_error.kind());
            assert_eq!(contents, fixture.contents);
            for (path, bytes) in frame.files {
                assert!(
                    fs::symlink_metadata(&path)
                        .expect("input kind retained")
                        .is_file()
                );
                assert_eq!(fs::read(&path).expect("input bytes retained"), bytes);
            }
            for (path, expected_names) in frame.directories {
                assert!(
                    fs::symlink_metadata(&path)
                        .expect("directory kind retained")
                        .is_dir()
                );
                let names = fs::read_dir(&path)
                    .expect("input directory retained")
                    .map(|entry| entry.expect("input entry").file_name())
                    .collect::<BTreeSet<_>>();
                assert_eq!(names, expected_names);
            }
        }

        pub(in crate::dependency_seed) fn control_budget_fixture(
            extra: usize,
        ) -> ControlBudgetFixture {
            const LIMIT: usize = 8 * 1024 * 1024;
            let owned = tempfile::tempdir().expect("seed budget fixture");
            let root = fs::canonicalize(owned.path()).expect("canonical root");
            let donor = root.join("donor");
            let immutable =
                super::super::fixture_unit(&donor, "dependency", "000000000000abcd", &[], false);
            let control =
                donor.join("debug/.fingerprint/dependency-000000000000abcd/lib-dependency.json");
            let mut bytes = vec![b' '; LIMIT.checked_add(extra).expect("bounded extra")];
            let json = b"{\"deps\":[]}";
            bytes
                .get_mut(..json.len())
                .expect("control prefix capacity")
                .copy_from_slice(json);
            fs::write(&control, &bytes).expect("regular bounded control");
            let worker = root.join("worker");
            ControlBudgetFixture {
                _owned: owned,
                root,
                donor,
                immutable,
                control,
                _bytes: bytes,
                worker,
            }
        }

        pub(in crate::dependency_seed) fn admission_fixture(hash: u64) -> AdmissionFixture {
            let parent = fs::canonicalize(temp_dir()).expect("canonical fixture parent");
            let owned = tempfile::tempdir_in(parent).expect("owned admission fixture");
            let donor = owned.path().join("donor");
            let worker = owned.path().join("worker");
            let unit_hash = format!("{hash:016x}");
            let source = fixture_unit(&donor, "dependency", &unit_hash, &[], false);
            let control = donor.join(format!("debug/.fingerprint/dependency-{unit_hash}"));
            let depinfo = donor.join(format!("debug/deps/dependency-{unit_hash}.d"));
            AdmissionFixture {
                control,
                depinfo,
                donor,
                owned,
                source,
                worker,
            }
        }

        pub(in crate::dependency_seed) fn copies_every_indexed_unit_fixture(
            count: u16,
        ) -> ManyUnitsFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let worker = root.join("worker");
            let sources = (0..count)
                .map(|index| {
                    fixture_unit(
                        &donor,
                        &format!("u{index:07}"),
                        &format!("{index:016x}"),
                        &[],
                        false,
                    )
                })
                .collect::<Vec<_>>();
            let immutable = sources
                .iter()
                .map(|source| source.path().to_path_buf())
                .collect::<Vec<_>>();

            ManyUnitsFixture {
                _temporary: temporary,
                root,
                donor,
                worker,
                _sources: sources,
                immutable,
            }
        }

        pub(in crate::dependency_seed) fn copies_immutable_leaf_fixture(
            bytes: &[u8],
        ) -> LeafFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let destination = root.join("destination");
            let immutable = fixture_unit(&donor, "dependency", "000000000000abcd", &[], false);
            let workspace_source = root.join("lib.rs");
            fs::write(&workspace_source, b"workspace source").expect("workspace source");
            let workspace_owner = fixture_unit(&donor, "workspace", "000000000000abce", &[], false);
            let workspace_control = donor.join("debug/.fingerprint/workspace-000000000000abce");
            fs::rename(
                workspace_control.join("lib-workspace.json"),
                workspace_control.join("test-lib-workspace.json"),
            )
            .expect("test unit control");
            fs::rename(
                workspace_control.join("lib-workspace"),
                workspace_control.join("test-lib-workspace"),
            )
            .expect("test unit identity");
            fs::write(
                donor.join("debug/deps/workspace-000000000000abce.d"),
                fixture_depinfo(
                    &donor
                        .join("debug/deps/workspace-000000000000abce")
                        .display()
                        .to_string(),
                    &[workspace_source.display().to_string()],
                ),
            )
            .expect("workspace depinfo");
            let artifact = "debug/deps/libdependency-000000000000abcd.rlib";
            fs::write(donor.join(artifact), bytes).expect("payload");
            {}
            let allowed = { vec![immutable.path().to_path_buf()] };

            LeafFixture {
                _temporary: temporary,
                root,
                donor,
                destination,
                _immutable: immutable,
                _workspace: workspace_owner,
                artifact,
                allowed,
            }
        }

        pub(in crate::dependency_seed) fn refuses_non_leaf_dependency_fixture(
            bytes: &[u8],
        ) -> LeafFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let destination = root.join("destination");
            let immutable =
                fixture_unit(&donor, "dependency", "000000000000abcd", &["other"], false);
            let workspace_source = root.join("lib.rs");
            fs::write(&workspace_source, b"workspace source").expect("workspace source");
            let workspace_owner = fixture_unit(&donor, "workspace", "000000000000abce", &[], false);
            let workspace_control = donor.join("debug/.fingerprint/workspace-000000000000abce");
            fs::rename(
                workspace_control.join("lib-workspace.json"),
                workspace_control.join("test-lib-workspace.json"),
            )
            .expect("test unit control");
            fs::rename(
                workspace_control.join("lib-workspace"),
                workspace_control.join("test-lib-workspace"),
            )
            .expect("test unit identity");
            fs::write(
                donor.join("debug/deps/workspace-000000000000abce.d"),
                fixture_depinfo(
                    &donor
                        .join("debug/deps/workspace-000000000000abce")
                        .display()
                        .to_string(),
                    &[workspace_source.display().to_string()],
                ),
            )
            .expect("workspace depinfo");
            let artifact = "debug/deps/libdependency-000000000000abcd.rlib";
            fs::write(donor.join(artifact), bytes).expect("payload");
            {}
            let allowed = { vec![immutable.path().to_path_buf()] };

            LeafFixture {
                _temporary: temporary,
                root,
                donor,
                destination,
                _immutable: immutable,
                _workspace: workspace_owner,
                artifact,
                allowed,
            }
        }

        pub(in crate::dependency_seed) fn refuses_mutable_leaf_fixture(
            bytes: &[u8],
        ) -> LeafFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let destination = root.join("destination");
            let immutable = fixture_unit(&donor, "dependency", "000000000000abcd", &[], false);
            let workspace_source = root.join("lib.rs");
            fs::write(&workspace_source, b"workspace source").expect("workspace source");
            let workspace_owner = fixture_unit(&donor, "workspace", "000000000000abce", &[], false);
            let workspace_control = donor.join("debug/.fingerprint/workspace-000000000000abce");
            fs::rename(
                workspace_control.join("lib-workspace.json"),
                workspace_control.join("test-lib-workspace.json"),
            )
            .expect("test unit control");
            fs::rename(
                workspace_control.join("lib-workspace"),
                workspace_control.join("test-lib-workspace"),
            )
            .expect("test unit identity");
            fs::write(
                donor.join("debug/deps/workspace-000000000000abce.d"),
                fixture_depinfo(
                    &donor
                        .join("debug/deps/workspace-000000000000abce")
                        .display()
                        .to_string(),
                    &[workspace_source.display().to_string()],
                ),
            )
            .expect("workspace depinfo");
            let artifact = "debug/deps/libdependency-000000000000abcd.rlib";
            fs::write(donor.join(artifact), bytes).expect("payload");
            {}
            let allowed = { Vec::new() };

            LeafFixture {
                _temporary: temporary,
                root,
                donor,
                destination,
                _immutable: immutable,
                _workspace: workspace_owner,
                artifact,
                allowed,
            }
        }

        pub(in crate::dependency_seed) fn preserves_existing_leaf_destination_fixture(
            bytes: &[u8],
        ) -> LeafFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let destination = root.join("destination");
            let immutable = fixture_unit(&donor, "dependency", "000000000000abcd", &[], false);
            let workspace_source = root.join("lib.rs");
            fs::write(&workspace_source, b"workspace source").expect("workspace source");
            let workspace_owner = fixture_unit(&donor, "workspace", "000000000000abce", &[], false);
            let workspace_control = donor.join("debug/.fingerprint/workspace-000000000000abce");
            fs::rename(
                workspace_control.join("lib-workspace.json"),
                workspace_control.join("test-lib-workspace.json"),
            )
            .expect("test unit control");
            fs::rename(
                workspace_control.join("lib-workspace"),
                workspace_control.join("test-lib-workspace"),
            )
            .expect("test unit identity");
            fs::write(
                donor.join("debug/deps/workspace-000000000000abce.d"),
                fixture_depinfo(
                    &donor
                        .join("debug/deps/workspace-000000000000abce")
                        .display()
                        .to_string(),
                    &[workspace_source.display().to_string()],
                ),
            )
            .expect("workspace depinfo");
            let artifact = "debug/deps/libdependency-000000000000abcd.rlib";
            fs::write(donor.join(artifact), bytes).expect("payload");

            fs::write(&destination, b"preserved").expect("foreign destination");
            let allowed = { vec![immutable.path().to_path_buf()] };

            LeafFixture {
                _temporary: temporary,
                root,
                donor,
                destination,
                _immutable: immutable,
                _workspace: workspace_owner,
                artifact,
                allowed,
            }
        }

        pub(in crate::dependency_seed) fn refuses_mutable_non_leaf_fixture(
            bytes: &[u8],
        ) -> LeafFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let destination = root.join("destination");
            let immutable =
                fixture_unit(&donor, "dependency", "000000000000abcd", &["other"], false);
            let workspace_source = root.join("lib.rs");
            fs::write(&workspace_source, b"workspace source").expect("workspace source");
            let workspace_owner = fixture_unit(&donor, "workspace", "000000000000abce", &[], false);
            let workspace_control = donor.join("debug/.fingerprint/workspace-000000000000abce");
            fs::rename(
                workspace_control.join("lib-workspace.json"),
                workspace_control.join("test-lib-workspace.json"),
            )
            .expect("test unit control");
            fs::rename(
                workspace_control.join("lib-workspace"),
                workspace_control.join("test-lib-workspace"),
            )
            .expect("test unit identity");
            fs::write(
                donor.join("debug/deps/workspace-000000000000abce.d"),
                fixture_depinfo(
                    &donor
                        .join("debug/deps/workspace-000000000000abce")
                        .display()
                        .to_string(),
                    &[workspace_source.display().to_string()],
                ),
            )
            .expect("workspace depinfo");
            let artifact = "debug/deps/libdependency-000000000000abcd.rlib";
            fs::write(donor.join(artifact), bytes).expect("payload");
            {}
            let allowed = { Vec::new() };

            LeafFixture {
                _temporary: temporary,
                root,
                donor,
                destination,
                _immutable: immutable,
                _workspace: workspace_owner,
                artifact,
                allowed,
            }
        }

        pub(in crate::dependency_seed) fn preserves_existing_non_leaf_destination_fixture(
            bytes: &[u8],
        ) -> LeafFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let destination = root.join("destination");
            let immutable =
                fixture_unit(&donor, "dependency", "000000000000abcd", &["other"], false);
            let workspace_source = root.join("lib.rs");
            fs::write(&workspace_source, b"workspace source").expect("workspace source");
            let workspace_owner = fixture_unit(&donor, "workspace", "000000000000abce", &[], false);
            let workspace_control = donor.join("debug/.fingerprint/workspace-000000000000abce");
            fs::rename(
                workspace_control.join("lib-workspace.json"),
                workspace_control.join("test-lib-workspace.json"),
            )
            .expect("test unit control");
            fs::rename(
                workspace_control.join("lib-workspace"),
                workspace_control.join("test-lib-workspace"),
            )
            .expect("test unit identity");
            fs::write(
                donor.join("debug/deps/workspace-000000000000abce.d"),
                fixture_depinfo(
                    &donor
                        .join("debug/deps/workspace-000000000000abce")
                        .display()
                        .to_string(),
                    &[workspace_source.display().to_string()],
                ),
            )
            .expect("workspace depinfo");
            let artifact = "debug/deps/libdependency-000000000000abcd.rlib";
            fs::write(donor.join(artifact), bytes).expect("payload");

            fs::write(&destination, b"preserved").expect("foreign destination");
            let allowed = { vec![immutable.path().to_path_buf()] };

            LeafFixture {
                _temporary: temporary,
                root,
                donor,
                destination,
                _immutable: immutable,
                _workspace: workspace_owner,
                artifact,
                allowed,
            }
        }

        pub(in crate::dependency_seed) fn preserves_existing_mutable_leaf_destination_fixture(
            bytes: &[u8],
        ) -> LeafFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let destination = root.join("destination");
            let immutable = fixture_unit(&donor, "dependency", "000000000000abcd", &[], false);
            let workspace_source = root.join("lib.rs");
            fs::write(&workspace_source, b"workspace source").expect("workspace source");
            let workspace_owner = fixture_unit(&donor, "workspace", "000000000000abce", &[], false);
            let workspace_control = donor.join("debug/.fingerprint/workspace-000000000000abce");
            fs::rename(
                workspace_control.join("lib-workspace.json"),
                workspace_control.join("test-lib-workspace.json"),
            )
            .expect("test unit control");
            fs::rename(
                workspace_control.join("lib-workspace"),
                workspace_control.join("test-lib-workspace"),
            )
            .expect("test unit identity");
            fs::write(
                donor.join("debug/deps/workspace-000000000000abce.d"),
                fixture_depinfo(
                    &donor
                        .join("debug/deps/workspace-000000000000abce")
                        .display()
                        .to_string(),
                    &[workspace_source.display().to_string()],
                ),
            )
            .expect("workspace depinfo");
            let artifact = "debug/deps/libdependency-000000000000abcd.rlib";
            fs::write(donor.join(artifact), bytes).expect("payload");

            fs::write(&destination, b"preserved").expect("foreign destination");
            let allowed = { Vec::new() };

            LeafFixture {
                _temporary: temporary,
                root,
                donor,
                destination,
                _immutable: immutable,
                _workspace: workspace_owner,
                artifact,
                allowed,
            }
        }

        pub(in crate::dependency_seed) fn preserves_existing_mutable_non_leaf_destination_fixture(
            bytes: &[u8],
        ) -> LeafFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let destination = root.join("destination");
            let immutable =
                fixture_unit(&donor, "dependency", "000000000000abcd", &["other"], false);
            let workspace_source = root.join("lib.rs");
            fs::write(&workspace_source, b"workspace source").expect("workspace source");
            let workspace_owner = fixture_unit(&donor, "workspace", "000000000000abce", &[], false);
            let workspace_control = donor.join("debug/.fingerprint/workspace-000000000000abce");
            fs::rename(
                workspace_control.join("lib-workspace.json"),
                workspace_control.join("test-lib-workspace.json"),
            )
            .expect("test unit control");
            fs::rename(
                workspace_control.join("lib-workspace"),
                workspace_control.join("test-lib-workspace"),
            )
            .expect("test unit identity");
            fs::write(
                donor.join("debug/deps/workspace-000000000000abce.d"),
                fixture_depinfo(
                    &donor
                        .join("debug/deps/workspace-000000000000abce")
                        .display()
                        .to_string(),
                    &[workspace_source.display().to_string()],
                ),
            )
            .expect("workspace depinfo");
            let artifact = "debug/deps/libdependency-000000000000abcd.rlib";
            fs::write(donor.join(artifact), bytes).expect("payload");

            fs::write(&destination, b"preserved").expect("foreign destination");
            let allowed = { Vec::new() };

            LeafFixture {
                _temporary: temporary,
                root,
                donor,
                destination,
                _immutable: immutable,
                _workspace: workspace_owner,
                artifact,
                allowed,
            }
        }

        pub(in crate::dependency_seed) fn excludes_workspace_test_library_fixture()
        -> WorkspaceFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let worker = root.join("worker");
            let plain = fixture_unit(&donor, "plain", "dddddddddddddddd", &[], false);
            let workspace = fixture_unit(&donor, "workspace", "cccccccccccccccc", &[], false);
            let consumer = fixture_unit(
                &donor,
                "consumer",
                "aaaaaaaaaaaaaaaa",
                &["workspace"],
                false,
            );
            let control_root = donor.join("debug/.fingerprint/workspace-cccccccccccccccc");
            let name = "test-lib-workspace";
            for suffix in ["", ".json"] {
                fs::rename(
                    control_root.join(format!("lib-workspace{suffix}")),
                    control_root.join(format!("{name}{suffix}")),
                )
                .expect("workspace target control");
            }
            {}

            WorkspaceFixture {
                _temporary: temporary,
                root,
                donor,
                worker,
                plain,
                workspace,
                consumer,
                control_root,
                name,
            }
        }

        pub(in crate::dependency_seed) fn excludes_workspace_binary_fixture() -> WorkspaceFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let worker = root.join("worker");
            let plain = fixture_unit(&donor, "plain", "dddddddddddddddd", &[], false);
            let workspace = fixture_unit(&donor, "workspace", "cccccccccccccccc", &[], false);
            let consumer = fixture_unit(
                &donor,
                "consumer",
                "aaaaaaaaaaaaaaaa",
                &["workspace"],
                false,
            );
            let control_root = donor.join("debug/.fingerprint/workspace-cccccccccccccccc");
            let name = "bin-dashed-target";
            for suffix in ["", ".json"] {
                fs::rename(
                    control_root.join(format!("lib-workspace{suffix}")),
                    control_root.join(format!("{name}{suffix}")),
                )
                .expect("workspace target control");
            }
            {}

            WorkspaceFixture {
                _temporary: temporary,
                root,
                donor,
                worker,
                plain,
                workspace,
                consumer,
                control_root,
                name,
            }
        }

        pub(in crate::dependency_seed) fn excludes_workspace_test_binary_fixture()
        -> WorkspaceFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let worker = root.join("worker");
            let plain = fixture_unit(&donor, "plain", "dddddddddddddddd", &[], false);
            let workspace = fixture_unit(&donor, "workspace", "cccccccccccccccc", &[], false);
            let consumer = fixture_unit(
                &donor,
                "consumer",
                "aaaaaaaaaaaaaaaa",
                &["workspace"],
                false,
            );
            let control_root = donor.join("debug/.fingerprint/workspace-cccccccccccccccc");
            let name = "test-bin-dashed-target";
            for suffix in ["", ".json"] {
                fs::rename(
                    control_root.join(format!("lib-workspace{suffix}")),
                    control_root.join(format!("{name}{suffix}")),
                )
                .expect("workspace target control");
            }
            {}

            WorkspaceFixture {
                _temporary: temporary,
                root,
                donor,
                worker,
                plain,
                workspace,
                consumer,
                control_root,
                name,
            }
        }

        pub(in crate::dependency_seed) fn excludes_workspace_integration_test_fixture()
        -> WorkspaceFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let worker = root.join("worker");
            let plain = fixture_unit(&donor, "plain", "dddddddddddddddd", &[], false);
            let workspace = fixture_unit(&donor, "workspace", "cccccccccccccccc", &[], false);
            let consumer = fixture_unit(
                &donor,
                "consumer",
                "aaaaaaaaaaaaaaaa",
                &["workspace"],
                false,
            );
            let control_root = donor.join("debug/.fingerprint/workspace-cccccccccccccccc");
            let name = "test-integration-test-interrupt";
            for suffix in ["", ".json"] {
                fs::rename(
                    control_root.join(format!("lib-workspace{suffix}")),
                    control_root.join(format!("{name}{suffix}")),
                )
                .expect("workspace target control");
            }
            {}

            WorkspaceFixture {
                _temporary: temporary,
                root,
                donor,
                worker,
                plain,
                workspace,
                consumer,
                control_root,
                name,
            }
        }

        pub(in crate::dependency_seed) fn excludes_workspace_example_fixture() -> WorkspaceFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let worker = root.join("worker");
            let plain = fixture_unit(&donor, "plain", "dddddddddddddddd", &[], false);
            let workspace = fixture_unit(&donor, "workspace", "cccccccccccccccc", &[], false);
            let consumer = fixture_unit(
                &donor,
                "consumer",
                "aaaaaaaaaaaaaaaa",
                &["workspace"],
                false,
            );
            let control_root = donor.join("debug/.fingerprint/workspace-cccccccccccccccc");
            let name = "example-demo";
            for suffix in ["", ".json"] {
                fs::rename(
                    control_root.join(format!("lib-workspace{suffix}")),
                    control_root.join(format!("{name}{suffix}")),
                )
                .expect("workspace target control");
            }
            {}

            WorkspaceFixture {
                _temporary: temporary,
                root,
                donor,
                worker,
                plain,
                workspace,
                consumer,
                control_root,
                name,
            }
        }

        pub(in crate::dependency_seed) fn refuses_unknown_workspace_target_fixture()
        -> WorkspaceFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let worker = root.join("worker");
            let plain = fixture_unit(&donor, "plain", "dddddddddddddddd", &[], false);
            let workspace = fixture_unit(&donor, "workspace", "cccccccccccccccc", &[], false);
            let consumer = fixture_unit(
                &donor,
                "consumer",
                "aaaaaaaaaaaaaaaa",
                &["workspace"],
                false,
            );
            let control_root = donor.join("debug/.fingerprint/workspace-cccccccccccccccc");
            let name = "unknown-workspace";
            for suffix in ["", ".json"] {
                fs::rename(
                    control_root.join(format!("lib-workspace{suffix}")),
                    control_root.join(format!("{name}{suffix}")),
                )
                .expect("workspace target control");
            }
            {}

            WorkspaceFixture {
                _temporary: temporary,
                root,
                donor,
                worker,
                plain,
                workspace,
                consumer,
                control_root,
                name,
            }
        }

        pub(in crate::dependency_seed) fn refuses_ambiguous_workspace_target_fixture()
        -> WorkspaceFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let worker = root.join("worker");
            let plain = fixture_unit(&donor, "plain", "dddddddddddddddd", &[], false);
            let workspace = fixture_unit(&donor, "workspace", "cccccccccccccccc", &[], false);
            let consumer = fixture_unit(
                &donor,
                "consumer",
                "aaaaaaaaaaaaaaaa",
                &["workspace"],
                false,
            );
            let control_root = donor.join("debug/.fingerprint/workspace-cccccccccccccccc");
            let name = "test-lib-workspace";
            for suffix in ["", ".json"] {
                fs::rename(
                    control_root.join(format!("lib-workspace{suffix}")),
                    control_root.join(format!("{name}{suffix}")),
                )
                .expect("workspace target control");
            }

            fs::write(control_root.join("bin-extra.json"), b"{}").expect("ambiguous control");

            WorkspaceFixture {
                _temporary: temporary,
                root,
                donor,
                worker,
                plain,
                workspace,
                consumer,
                control_root,
                name,
            }
        }

        pub(in crate::dependency_seed) fn refuses_short_dependency_tuple_fixture() -> GraphFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let destination = root.join("destination");
            let origin = fixture_unit(&donor, "origin", "cccccccccccccccc", &[], false);
            let consumer = fixture_unit(&donor, "consumer", "aaaaaaaaaaaaaaaa", &["origin"], false);
            let fingerprint = donor.join("debug/.fingerprint/consumer-aaaaaaaaaaaaaaaa");
            {
                fs::write(
                    fingerprint.join("lib-consumer.json"),
                    b"{\"deps\":[[1,\"origin\",false]]}",
                )
            }
            .expect("invalid control fixture");
            {}
            {}
            {}
            let expected = fs::read(fingerprint.join("lib-consumer")).expect("donor identity");

            GraphFixture {
                _temporary: temporary,
                root,
                donor,
                destination,
                origin,
                consumer,
                fingerprint,
                expected,
            }
        }

        pub(in crate::dependency_seed) fn refuses_nonnumeric_dependency_reference_fixture()
        -> GraphFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let destination = root.join("destination");
            let origin = fixture_unit(&donor, "origin", "cccccccccccccccc", &[], false);
            let consumer = fixture_unit(&donor, "consumer", "aaaaaaaaaaaaaaaa", &["origin"], false);
            let fingerprint = donor.join("debug/.fingerprint/consumer-aaaaaaaaaaaaaaaa");
            {
                fs::write(
                    fingerprint.join("lib-consumer.json"),
                    b"{\"deps\":[[1,\"origin\",false,\"unknown\"]]}",
                )
            }
            .expect("invalid control fixture");
            {}
            {}
            {}
            let expected = fs::read(fingerprint.join("lib-consumer")).expect("donor identity");

            GraphFixture {
                _temporary: temporary,
                root,
                donor,
                destination,
                origin,
                consumer,
                fingerprint,
                expected,
            }
        }

        pub(in crate::dependency_seed) fn refuses_invalid_unit_identity_fixture() -> GraphFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let destination = root.join("destination");
            let origin = fixture_unit(&donor, "origin", "cccccccccccccccc", &[], false);
            let consumer = fixture_unit(&donor, "consumer", "aaaaaaaaaaaaaaaa", &["origin"], false);
            let fingerprint = donor.join("debug/.fingerprint/consumer-aaaaaaaaaaaaaaaa");
            { fs::write(fingerprint.join("lib-consumer"), b"invalid") }
                .expect("invalid control fixture");
            {}
            {}
            {}
            let expected = fs::read(fingerprint.join("lib-consumer")).expect("donor identity");

            GraphFixture {
                _temporary: temporary,
                root,
                donor,
                destination,
                origin,
                consumer,
                fingerprint,
                expected,
            }
        }

        pub(in crate::dependency_seed) fn refuses_macro_identity_alias_fixture() -> GraphFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let destination = root.join("destination");
            let origin = fixture_unit(&donor, "origin", "cccccccccccccccc", &[], true);
            let consumer = fixture_unit(&donor, "consumer", "aaaaaaaaaaaaaaaa", &["origin"], false);
            let fingerprint = donor.join("debug/.fingerprint/consumer-aaaaaaaaaaaaaaaa");
            {
                fs::copy(
                    donor.join("debug/.fingerprint/origin-cccccccccccccccc/lib-origin"),
                    fingerprint.join("lib-consumer"),
                )
                .map(|_bytes| ())
            }
            .expect("invalid control fixture");
            {}
            {}
            {}
            let expected = fs::read(fingerprint.join("lib-consumer")).expect("donor identity");

            GraphFixture {
                _temporary: temporary,
                root,
                donor,
                destination,
                origin,
                consumer,
                fingerprint,
                expected,
            }
        }

        pub(in crate::dependency_seed) fn refuses_mutable_identity_alias_fixture() -> GraphFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let destination = root.join("destination");
            let origin = fixture_unit(&donor, "origin", "cccccccccccccccc", &[], false);
            let consumer = fixture_unit(&donor, "consumer", "aaaaaaaaaaaaaaaa", &["origin"], false);
            let fingerprint = donor.join("debug/.fingerprint/consumer-aaaaaaaaaaaaaaaa");
            {
                fs::copy(
                    donor.join("debug/.fingerprint/origin-cccccccccccccccc/lib-origin"),
                    fingerprint.join("lib-consumer"),
                )
                .map(|_bytes| ())
            }
            .expect("invalid control fixture");
            {}
            {}
            {}
            let expected = fs::read(fingerprint.join("lib-consumer")).expect("donor identity");

            GraphFixture {
                _temporary: temporary,
                root,
                donor,
                destination,
                origin,
                consumer,
                fingerprint,
                expected,
            }
        }

        pub(in crate::dependency_seed) fn refuses_partial_mutable_library_alias_fixture()
        -> GraphFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let destination = root.join("destination");
            let origin = fixture_unit(&donor, "origin", "cccccccccccccccc", &[], false);
            let consumer = fixture_unit(&donor, "consumer", "aaaaaaaaaaaaaaaa", &["origin"], false);
            let fingerprint = donor.join("debug/.fingerprint/consumer-aaaaaaaaaaaaaaaa");
            {
                fs::copy(
                    donor.join("debug/.fingerprint/origin-cccccccccccccccc/lib-origin"),
                    fingerprint.join("lib-consumer"),
                )
                .map(|_bytes| ())
            }
            .expect("invalid control fixture");

            fs::remove_file(
                donor.join("debug/.fingerprint/origin-cccccccccccccccc/lib-origin.json"),
            )
            .expect("incomplete mutable library control");
            {}
            {}
            let expected = fs::read(fingerprint.join("lib-consumer")).expect("donor identity");

            GraphFixture {
                _temporary: temporary,
                root,
                donor,
                destination,
                origin,
                consumer,
                fingerprint,
                expected,
            }
        }

        pub(in crate::dependency_seed) fn refuses_workspace_test_identity_alias_fixture()
        -> GraphFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let destination = root.join("destination");
            let origin = fixture_unit(&donor, "origin", "cccccccccccccccc", &[], false);
            let consumer = fixture_unit(&donor, "consumer", "aaaaaaaaaaaaaaaa", &["origin"], false);
            let fingerprint = donor.join("debug/.fingerprint/consumer-aaaaaaaaaaaaaaaa");
            {
                fs::copy(
                    donor.join("debug/.fingerprint/origin-cccccccccccccccc/lib-origin"),
                    fingerprint.join("lib-consumer"),
                )
                .map(|_bytes| ())
            }
            .expect("invalid control fixture");
            {}
            {
                let origin_control = donor.join("debug/.fingerprint/origin-cccccccccccccccc");
                for suffix in ["", ".json"] {
                    fs::rename(
                        origin_control.join(format!("lib-origin{suffix}")),
                        origin_control.join(format!("test-lib-origin{suffix}")),
                    )
                    .expect("excluded mutable test unit identity alias");
                }
            }
            {}
            let expected = fs::read(fingerprint.join("lib-consumer")).expect("donor identity");

            GraphFixture {
                _temporary: temporary,
                root,
                donor,
                destination,
                origin,
                consumer,
                fingerprint,
                expected,
            }
        }

        pub(in crate::dependency_seed) fn copies_immutable_dependency_closure_fixture()
        -> ClosureFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let destination = root.join("destination");
            let origin = fixture_unit(&donor, "origin", "cccccccccccccccc", &[], false);
            let middle = fixture_unit(&donor, "middle", "bbbbbbbbbbbbbbbb", &["origin"], false);
            let indirect = fixture_unit(&donor, "indirect", "aaaaaaaaaaaaaaaa", &["middle"], false);
            let plain = fixture_unit(&donor, "plain", "dddddddddddddddd", &[], false);
            let missing = fixture_unit(&donor, "missing", "eeeeeeeeeeeeeeee", &["absent"], false);
            let mut immutable = vec![
                middle.path().to_path_buf(),
                indirect.path().to_path_buf(),
                plain.path().to_path_buf(),
                missing.path().to_path_buf(),
            ];

            immutable.push(origin.path().to_path_buf());

            ClosureFixture {
                _temporary: temporary,
                root,
                donor,
                destination,
                _origin: origin,
                _middle: middle,
                _indirect: indirect,
                _plain: plain,
                _missing: missing,
                immutable,
            }
        }

        pub(in crate::dependency_seed) fn prunes_mutable_dependency_closure_fixture()
        -> ClosureFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let destination = root.join("destination");
            let origin = fixture_unit(&donor, "origin", "cccccccccccccccc", &[], false);
            let middle = fixture_unit(&donor, "middle", "bbbbbbbbbbbbbbbb", &["origin"], false);
            let indirect = fixture_unit(&donor, "indirect", "aaaaaaaaaaaaaaaa", &["middle"], false);
            let plain = fixture_unit(&donor, "plain", "dddddddddddddddd", &[], false);
            let missing = fixture_unit(&donor, "missing", "eeeeeeeeeeeeeeee", &["absent"], false);
            let immutable = vec![
                middle.path().to_path_buf(),
                indirect.path().to_path_buf(),
                plain.path().to_path_buf(),
                missing.path().to_path_buf(),
            ];
            {}

            ClosureFixture {
                _temporary: temporary,
                root,
                donor,
                destination,
                _origin: origin,
                _middle: middle,
                _indirect: indirect,
                _plain: plain,
                _missing: missing,
                immutable,
            }
        }

        pub(in crate::dependency_seed) fn prunes_macro_dependency_closure_fixture() -> ClosureFixture
        {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let destination = root.join("destination");
            let origin = fixture_unit(&donor, "origin", "cccccccccccccccc", &[], true);
            let middle = fixture_unit(&donor, "middle", "bbbbbbbbbbbbbbbb", &["origin"], false);
            let indirect = fixture_unit(&donor, "indirect", "aaaaaaaaaaaaaaaa", &["middle"], false);
            let plain = fixture_unit(&donor, "plain", "dddddddddddddddd", &[], false);
            let missing = fixture_unit(&donor, "missing", "eeeeeeeeeeeeeeee", &["absent"], false);
            let mut immutable = vec![
                middle.path().to_path_buf(),
                indirect.path().to_path_buf(),
                plain.path().to_path_buf(),
                missing.path().to_path_buf(),
            ];

            immutable.push(origin.path().to_path_buf());

            ClosureFixture {
                _temporary: temporary,
                root,
                donor,
                destination,
                _origin: origin,
                _middle: middle,
                _indirect: indirect,
                _plain: plain,
                _missing: missing,
                immutable,
            }
        }

        pub(in crate::dependency_seed) fn prunes_mutable_macro_dependency_closure_fixture()
        -> ClosureFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let destination = root.join("destination");
            let origin = fixture_unit(&donor, "origin", "cccccccccccccccc", &[], true);
            let middle = fixture_unit(&donor, "middle", "bbbbbbbbbbbbbbbb", &["origin"], false);
            let indirect = fixture_unit(&donor, "indirect", "aaaaaaaaaaaaaaaa", &["middle"], false);
            let plain = fixture_unit(&donor, "plain", "dddddddddddddddd", &[], false);
            let missing = fixture_unit(&donor, "missing", "eeeeeeeeeeeeeeee", &["absent"], false);
            let immutable = vec![
                middle.path().to_path_buf(),
                indirect.path().to_path_buf(),
                plain.path().to_path_buf(),
                missing.path().to_path_buf(),
            ];
            {}

            ClosureFixture {
                _temporary: temporary,
                root,
                donor,
                destination,
                _origin: origin,
                _middle: middle,
                _indirect: indirect,
                _plain: plain,
                _missing: missing,
                immutable,
            }
        }

        pub(in crate::dependency_seed) fn unknown_non_library_fixture(
            bytes: &[u8],
        ) -> UnknownFixture {
            let fixture = admission_fixture(0xabcd);
            fs::write(
                fixture
                    .donor
                    .join("debug/deps/libdependency-000000000000abcd.rlib"),
                bytes,
            )
            .expect("payload");
            let independent = fixture_unit(
                &fixture.donor,
                "independent",
                "000000000000abcf",
                &[],
                false,
            );
            // Keep the second immutable source alive together with the primary donor owner.
            let control = fixture.control.clone();
            fs::rename(
                control.join("lib-dependency"),
                control.join("test-lib-dependency"),
            )
            .expect("test identity");
            fs::rename(
                control.join("lib-dependency.json"),
                control.join("test-lib-dependency.json"),
            )
            .expect("test control");
            UnknownFixture {
                fixture,
                independent,
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_non_unicode_depinfo() {
            let fixture = admission_fixture(HASH);
            let document = vec![255];
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [
                fixture.control.join("lib-dependency.json"),
                fixture.control.join("lib-dependency"),
                fixture
                    .donor
                    .join(format!("debug/deps/libdependency-{HASH:016x}.rlib")),
                fixture.source.path().join("lib.rs"),
            ]
            .map(|path| {
                let bytes = fs::read(&path).expect("retained input");
                (path, bytes)
            });
            let result = seed(
                &fixture.donor,
                &fixture.worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            );
            let error = result.expect_err("invalid control");
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "non-Unicode Cargo depinfo");
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            for (path, bytes) in retained {
                assert_eq!(fs::read(path).expect("retained input"), bytes);
            }
            assert_eq!(
                fs::read(&fixture.depinfo).expect("retained control"),
                document
            );
            assert_eq!(
                fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG"))
                    .expect_err("no donor tag publication")
                    .kind(),
                ErrorKind::NotFound
            );
        }

        #[cfg(unix)]
        #[test]
        fn refuses_backslash_depinfo() {
            let fixture = admission_fixture(HASH);
            let document = b"\\".to_vec();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [
                fixture.control.join("lib-dependency.json"),
                fixture.control.join("lib-dependency"),
                fixture
                    .donor
                    .join(format!("debug/deps/libdependency-{HASH:016x}.rlib")),
                fixture.source.path().join("lib.rs"),
            ]
            .map(|path| {
                let bytes = fs::read(&path).expect("retained input");
                (path, bytes)
            });
            let result = seed(
                &fixture.donor,
                &fixture.worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            );
            let error = result.expect_err("invalid control");
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "unsupported leaf depinfo");
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            for (path, bytes) in retained {
                assert_eq!(fs::read(path).expect("retained input"), bytes);
            }
            assert_eq!(
                fs::read(&fixture.depinfo).expect("retained control"),
                document
            );
            assert_eq!(
                fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG"))
                    .expect_err("no donor tag publication")
                    .kind(),
                ErrorKind::NotFound
            );
        }

        #[cfg(unix)]
        #[test]
        fn refuses_comment_depinfo() {
            let fixture = admission_fixture(HASH);
            let document = b"# unsupported".to_vec();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [
                fixture.control.join("lib-dependency.json"),
                fixture.control.join("lib-dependency"),
                fixture
                    .donor
                    .join(format!("debug/deps/libdependency-{HASH:016x}.rlib")),
                fixture.source.path().join("lib.rs"),
            ]
            .map(|path| {
                let bytes = fs::read(&path).expect("retained input");
                (path, bytes)
            });
            let result = seed(
                &fixture.donor,
                &fixture.worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            );
            let error = result.expect_err("invalid control");
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "depinfo contains no source rules");
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            for (path, bytes) in retained {
                assert_eq!(fs::read(path).expect("retained input"), bytes);
            }
            assert_eq!(
                fs::read(&fixture.depinfo).expect("retained control"),
                document
            );
            assert_eq!(
                fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG"))
                    .expect_err("no donor tag publication")
                    .kind(),
                ErrorKind::NotFound
            );
        }

        #[cfg(unix)]
        #[test]
        fn refuses_tab_depinfo() {
            let fixture = admission_fixture(HASH);
            let document = b"\t".to_vec();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [
                fixture.control.join("lib-dependency.json"),
                fixture.control.join("lib-dependency"),
                fixture
                    .donor
                    .join(format!("debug/deps/libdependency-{HASH:016x}.rlib")),
                fixture.source.path().join("lib.rs"),
            ]
            .map(|path| {
                let bytes = fs::read(&path).expect("retained input");
                (path, bytes)
            });
            let result = seed(
                &fixture.donor,
                &fixture.worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            );
            let error = result.expect_err("invalid control");
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "unsupported leaf depinfo");
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            for (path, bytes) in retained {
                assert_eq!(fs::read(path).expect("retained input"), bytes);
            }
            assert_eq!(
                fs::read(&fixture.depinfo).expect("retained control"),
                document
            );
            assert_eq!(
                fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG"))
                    .expect_err("no donor tag publication")
                    .kind(),
                ErrorKind::NotFound
            );
        }

        #[cfg(unix)]
        #[test]
        fn refuses_missing_rule_delimiter() {
            let fixture = admission_fixture(HASH);
            let document = b"missing delimiter".to_vec();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [
                fixture.control.join("lib-dependency.json"),
                fixture.control.join("lib-dependency"),
                fixture
                    .donor
                    .join(format!("debug/deps/libdependency-{HASH:016x}.rlib")),
                fixture.source.path().join("lib.rs"),
            ]
            .map(|path| {
                let bytes = fs::read(&path).expect("retained input");
                (path, bytes)
            });
            let result = seed(
                &fixture.donor,
                &fixture.worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            );
            let error = result.expect_err("invalid control");
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "missing rule delimiter");
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            for (path, bytes) in retained {
                assert_eq!(fs::read(path).expect("retained input"), bytes);
            }
            assert_eq!(
                fs::read(&fixture.depinfo).expect("retained control"),
                document
            );
            assert_eq!(
                fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG"))
                    .expect_err("no donor tag publication")
                    .kind(),
                ErrorKind::NotFound
            );
        }

        #[cfg(unix)]
        #[test]
        fn refuses_empty_rule_target() {
            let fixture = admission_fixture(HASH);
            let document = b": source".to_vec();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [
                fixture.control.join("lib-dependency.json"),
                fixture.control.join("lib-dependency"),
                fixture
                    .donor
                    .join(format!("debug/deps/libdependency-{HASH:016x}.rlib")),
                fixture.source.path().join("lib.rs"),
            ]
            .map(|path| {
                let bytes = fs::read(&path).expect("retained input");
                (path, bytes)
            });
            let result = seed(
                &fixture.donor,
                &fixture.worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            );
            let error = result.expect_err("invalid control");
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "unsupported leaf rule");
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            for (path, bytes) in retained {
                assert_eq!(fs::read(path).expect("retained input"), bytes);
            }
            assert_eq!(
                fs::read(&fixture.depinfo).expect("retained control"),
                document
            );
            assert_eq!(
                fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG"))
                    .expect_err("no donor tag publication")
                    .kind(),
                ErrorKind::NotFound
            );
        }

        #[cfg(unix)]
        #[test]
        fn refuses_space_in_rule_target() {
            let fixture = admission_fixture(HASH);
            let document = b"a b: source".to_vec();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [
                fixture.control.join("lib-dependency.json"),
                fixture.control.join("lib-dependency"),
                fixture
                    .donor
                    .join(format!("debug/deps/libdependency-{HASH:016x}.rlib")),
                fixture.source.path().join("lib.rs"),
            ]
            .map(|path| {
                let bytes = fs::read(&path).expect("retained input");
                (path, bytes)
            });
            let result = seed(
                &fixture.donor,
                &fixture.worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            );
            let error = result.expect_err("invalid control");
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "unsupported leaf rule");
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            for (path, bytes) in retained {
                assert_eq!(fs::read(path).expect("retained input"), bytes);
            }
            assert_eq!(
                fs::read(&fixture.depinfo).expect("retained control"),
                document
            );
            assert_eq!(
                fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG"))
                    .expect_err("no donor tag publication")
                    .kind(),
                ErrorKind::NotFound
            );
        }

        #[cfg(unix)]
        #[test]
        fn refuses_colon_in_dependencies() {
            let fixture = admission_fixture(HASH);
            let document = b"producer: source:other".to_vec();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [
                fixture.control.join("lib-dependency.json"),
                fixture.control.join("lib-dependency"),
                fixture
                    .donor
                    .join(format!("debug/deps/libdependency-{HASH:016x}.rlib")),
                fixture.source.path().join("lib.rs"),
            ]
            .map(|path| {
                let bytes = fs::read(&path).expect("retained input");
                (path, bytes)
            });
            let result = seed(
                &fixture.donor,
                &fixture.worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            );
            let error = result.expect_err("invalid control");
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "unsupported leaf rule");
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            for (path, bytes) in retained {
                assert_eq!(fs::read(path).expect("retained input"), bytes);
            }
            assert_eq!(
                fs::read(&fixture.depinfo).expect("retained control"),
                document
            );
            assert_eq!(
                fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG"))
                    .expect_err("no donor tag publication")
                    .kind(),
                ErrorKind::NotFound
            );
        }

        #[cfg(unix)]
        #[test]
        fn refuses_relative_phony() {
            let fixture = admission_fixture(HASH);
            let document = b"relative:".to_vec();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [
                fixture.control.join("lib-dependency.json"),
                fixture.control.join("lib-dependency"),
                fixture
                    .donor
                    .join(format!("debug/deps/libdependency-{HASH:016x}.rlib")),
                fixture.source.path().join("lib.rs"),
            ]
            .map(|path| {
                let bytes = fs::read(&path).expect("retained input");
                (path, bytes)
            });
            let result = seed(
                &fixture.donor,
                &fixture.worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            );
            assert_eq!(
                result.expect_err("no admitted payload").to_string(),
                "no relocatable dependency units"
            );
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            for (path, bytes) in retained {
                assert_eq!(fs::read(path).expect("retained input"), bytes);
            }
            assert_eq!(
                fs::read(&fixture.depinfo).expect("retained control"),
                document
            );
            assert_eq!(
                fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG"))
                    .expect_err("no donor tag publication")
                    .kind(),
                ErrorKind::NotFound
            );
        }

        #[cfg(unix)]
        #[test]
        fn refuses_foreign_phony() {
            let fixture = admission_fixture(HASH);
            let document = format!("{}:", fixture.owned.path().display()).into_bytes();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [
                fixture.control.join("lib-dependency.json"),
                fixture.control.join("lib-dependency"),
                fixture
                    .donor
                    .join(format!("debug/deps/libdependency-{HASH:016x}.rlib")),
                fixture.source.path().join("lib.rs"),
            ]
            .map(|path| {
                let bytes = fs::read(&path).expect("retained input");
                (path, bytes)
            });
            let result = seed(
                &fixture.donor,
                &fixture.worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            );
            assert_eq!(
                result.expect_err("no admitted payload").to_string(),
                "no relocatable dependency units"
            );
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            for (path, bytes) in retained {
                assert_eq!(fs::read(path).expect("retained input"), bytes);
            }
            assert_eq!(
                fs::read(&fixture.depinfo).expect("retained control"),
                document
            );
            assert_eq!(
                fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG"))
                    .expect_err("no donor tag publication")
                    .kind(),
                ErrorKind::NotFound
            );
        }

        #[cfg(unix)]
        #[test]
        fn refuses_aliased_phony() {
            let fixture = admission_fixture(HASH);
            let alias = fixture.owned.path().join("source-alias");
            symlink(fixture.source.path(), &alias).expect("alias");
            let document = format!("{}:", alias.display()).into_bytes();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [
                fixture.control.join("lib-dependency.json"),
                fixture.control.join("lib-dependency"),
                fixture
                    .donor
                    .join(format!("debug/deps/libdependency-{HASH:016x}.rlib")),
                fixture.source.path().join("lib.rs"),
            ]
            .map(|path| {
                let bytes = fs::read(&path).expect("retained input");
                (path, bytes)
            });
            let result = seed(
                &fixture.donor,
                &fixture.worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            );
            assert_eq!(
                result.expect_err("no admitted payload").to_string(),
                "no relocatable dependency units"
            );
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            for (path, bytes) in retained {
                assert_eq!(fs::read(path).expect("retained input"), bytes);
            }
            assert_eq!(
                fs::read(&fixture.depinfo).expect("retained control"),
                document
            );
            assert_eq!(
                fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG"))
                    .expect_err("no donor tag publication")
                    .kind(),
                ErrorKind::NotFound
            );
        }

        #[cfg(unix)]
        #[test]
        fn refuses_foreign_producer() {
            let fixture = admission_fixture(HASH);
            let document = format!(
                "foreign: {}",
                fixture.source.path().join("lib.rs").display()
            )
            .into_bytes();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [
                fixture.control.join("lib-dependency.json"),
                fixture.control.join("lib-dependency"),
                fixture
                    .donor
                    .join(format!("debug/deps/libdependency-{HASH:016x}.rlib")),
                fixture.source.path().join("lib.rs"),
            ]
            .map(|path| {
                let bytes = fs::read(&path).expect("retained input");
                (path, bytes)
            });
            let result = seed(
                &fixture.donor,
                &fixture.worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            );
            let error = result.expect_err("invalid control");
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "unsupported leaf producer");
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            for (path, bytes) in retained {
                assert_eq!(fs::read(path).expect("retained input"), bytes);
            }
            assert_eq!(
                fs::read(&fixture.depinfo).expect("retained control"),
                document
            );
            assert_eq!(
                fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG"))
                    .expect_err("no donor tag publication")
                    .kind(),
                ErrorKind::NotFound
            );
        }

        #[cfg(unix)]
        #[test]
        fn refuses_missing_source_delimiter() {
            let fixture = admission_fixture(HASH);
            let document = format!("{}:source", fixture.depinfo.display()).into_bytes();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [
                fixture.control.join("lib-dependency.json"),
                fixture.control.join("lib-dependency"),
                fixture
                    .donor
                    .join(format!("debug/deps/libdependency-{HASH:016x}.rlib")),
                fixture.source.path().join("lib.rs"),
            ]
            .map(|path| {
                let bytes = fs::read(&path).expect("retained input");
                (path, bytes)
            });
            let result = seed(
                &fixture.donor,
                &fixture.worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            );
            let error = result.expect_err("invalid control");
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "unsupported source delimiter");
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            for (path, bytes) in retained {
                assert_eq!(fs::read(path).expect("retained input"), bytes);
            }
            assert_eq!(
                fs::read(&fixture.depinfo).expect("retained control"),
                document
            );
            assert_eq!(
                fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG"))
                    .expect_err("no donor tag publication")
                    .kind(),
                ErrorKind::NotFound
            );
        }

        #[cfg(unix)]
        #[test]
        fn refuses_empty_source_word() {
            let fixture = admission_fixture(HASH);
            let document = format!("{}:  source", fixture.depinfo.display()).into_bytes();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [
                fixture.control.join("lib-dependency.json"),
                fixture.control.join("lib-dependency"),
                fixture
                    .donor
                    .join(format!("debug/deps/libdependency-{HASH:016x}.rlib")),
                fixture.source.path().join("lib.rs"),
            ]
            .map(|path| {
                let bytes = fs::read(&path).expect("retained input");
                (path, bytes)
            });
            let result = seed(
                &fixture.donor,
                &fixture.worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            );
            let error = result.expect_err("invalid control");
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "empty source path");
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            for (path, bytes) in retained {
                assert_eq!(fs::read(path).expect("retained input"), bytes);
            }
            assert_eq!(
                fs::read(&fixture.depinfo).expect("retained control"),
                document
            );
            assert_eq!(
                fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG"))
                    .expect_err("no donor tag publication")
                    .kind(),
                ErrorKind::NotFound
            );
        }

        #[cfg(unix)]
        #[test]
        fn refuses_missing_source() {
            let fixture = admission_fixture(HASH);
            let document = format!(
                "{}: {}",
                fixture.depinfo.display(),
                fixture.source.path().join("missing").display()
            )
            .into_bytes();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [
                fixture.control.join("lib-dependency.json"),
                fixture.control.join("lib-dependency"),
                fixture
                    .donor
                    .join(format!("debug/deps/libdependency-{HASH:016x}.rlib")),
                fixture.source.path().join("lib.rs"),
            ]
            .map(|path| {
                let bytes = fs::read(&path).expect("retained input");
                (path, bytes)
            });
            let result = seed(
                &fixture.donor,
                &fixture.worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            );
            assert_eq!(
                result.expect_err("no admitted payload").to_string(),
                "no relocatable dependency units"
            );
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            for (path, bytes) in retained {
                assert_eq!(fs::read(path).expect("retained input"), bytes);
            }
            assert_eq!(
                fs::read(&fixture.depinfo).expect("retained control"),
                document
            );
            assert_eq!(
                fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG"))
                    .expect_err("no donor tag publication")
                    .kind(),
                ErrorKind::NotFound
            );
        }

        #[cfg(unix)]
        #[test]
        fn refuses_relative_source() {
            let fixture = admission_fixture(HASH);
            let document = format!("{}: .", fixture.depinfo.display()).into_bytes();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [
                fixture.control.join("lib-dependency.json"),
                fixture.control.join("lib-dependency"),
                fixture
                    .donor
                    .join(format!("debug/deps/libdependency-{HASH:016x}.rlib")),
                fixture.source.path().join("lib.rs"),
            ]
            .map(|path| {
                let bytes = fs::read(&path).expect("retained input");
                (path, bytes)
            });
            let result = seed(
                &fixture.donor,
                &fixture.worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            );
            assert_eq!(
                result.expect_err("no admitted payload").to_string(),
                "no relocatable dependency units"
            );
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            for (path, bytes) in retained {
                assert_eq!(fs::read(path).expect("retained input"), bytes);
            }
            assert_eq!(
                fs::read(&fixture.depinfo).expect("retained control"),
                document
            );
            assert_eq!(
                fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG"))
                    .expect_err("no donor tag publication")
                    .kind(),
                ErrorKind::NotFound
            );
        }

        #[cfg(unix)]
        #[test]
        fn refuses_aliased_source() {
            let fixture = admission_fixture(HASH);
            let alias = fixture.owned.path().join("source-alias");
            symlink(fixture.source.path(), &alias).expect("alias");
            let document = format!(
                "{}: {}",
                fixture.depinfo.display(),
                alias.join("lib.rs").display()
            )
            .into_bytes();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [
                fixture.control.join("lib-dependency.json"),
                fixture.control.join("lib-dependency"),
                fixture
                    .donor
                    .join(format!("debug/deps/libdependency-{HASH:016x}.rlib")),
                fixture.source.path().join("lib.rs"),
            ]
            .map(|path| {
                let bytes = fs::read(&path).expect("retained input");
                (path, bytes)
            });
            let result = seed(
                &fixture.donor,
                &fixture.worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            );
            assert_eq!(
                result.expect_err("no admitted payload").to_string(),
                "no relocatable dependency units"
            );
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            for (path, bytes) in retained {
                assert_eq!(fs::read(path).expect("retained input"), bytes);
            }
            assert_eq!(
                fs::read(&fixture.depinfo).expect("retained control"),
                document
            );
            assert_eq!(
                fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG"))
                    .expect_err("no donor tag publication")
                    .kind(),
                ErrorKind::NotFound
            );
        }

        #[cfg(unix)]
        #[test]
        fn refuses_workspace_source() {
            let fixture = admission_fixture(HASH);
            let workspace_source = fixture.owned.path().join("lib.rs");
            fs::write(&workspace_source, b"workspace").expect("workspace source");
            let document = format!(
                "{}: {}",
                fixture.depinfo.display(),
                workspace_source.display()
            )
            .into_bytes();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [
                fixture.control.join("lib-dependency.json"),
                fixture.control.join("lib-dependency"),
                fixture
                    .donor
                    .join(format!("debug/deps/libdependency-{HASH:016x}.rlib")),
                fixture.source.path().join("lib.rs"),
            ]
            .map(|path| {
                let bytes = fs::read(&path).expect("retained input");
                (path, bytes)
            });
            let result = seed(
                &fixture.donor,
                &fixture.worker,
                fixture.owned.path(),
                &[
                    fixture.source.path().to_path_buf(),
                    fixture.owned.path().to_path_buf(),
                ],
            );
            assert_eq!(
                result.expect_err("no admitted payload").to_string(),
                "no relocatable dependency units"
            );
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            for (path, bytes) in retained {
                assert_eq!(fs::read(path).expect("retained input"), bytes);
            }
            assert_eq!(
                fs::read(&fixture.depinfo).expect("retained control"),
                document
            );
            assert_eq!(
                fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG"))
                    .expect_err("no donor tag publication")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(
                fs::read(workspace_source).expect("mutable workspace source retained"),
                b"workspace"
            );
        }

        #[cfg(unix)]
        #[test]
        fn refuses_donor_source() {
            let fixture = admission_fixture(HASH);
            let workspace = tempfile::tempdir().expect("separate workspace");
            let workspace_path = fs::canonicalize(workspace.path()).expect("workspace root");
            let document = format!(
                "{}: {}",
                fixture.depinfo.display(),
                fixture.donor.join("debug/deps").display()
            )
            .into_bytes();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [
                fixture.control.join("lib-dependency.json"),
                fixture.control.join("lib-dependency"),
                fixture
                    .donor
                    .join(format!("debug/deps/libdependency-{HASH:016x}.rlib")),
                fixture.source.path().join("lib.rs"),
            ]
            .map(|path| {
                let bytes = fs::read(&path).expect("retained input");
                (path, bytes)
            });
            let result = seed(
                &fixture.donor,
                &fixture.worker,
                &workspace_path,
                &[fixture.source.path().to_path_buf(), fixture.donor.clone()],
            );
            assert_eq!(
                result.expect_err("no admitted payload").to_string(),
                "no relocatable dependency units"
            );
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            for (path, bytes) in retained {
                assert_eq!(fs::read(path).expect("retained input"), bytes);
            }
            assert_eq!(
                fs::read(&fixture.depinfo).expect("retained control"),
                document
            );
            assert_eq!(
                fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG"))
                    .expect_err("no donor tag publication")
                    .kind(),
                ErrorKind::NotFound
            );
        }

        #[cfg(unix)]
        #[test]
        fn refuses_unallowlisted_source() {
            let fixture = admission_fixture(HASH);
            let workspace = tempfile::tempdir().expect("separate workspace");
            let workspace_path = fs::canonicalize(workspace.path()).expect("workspace root");
            let document = format!(
                "{}: {}",
                fixture.depinfo.display(),
                fixture.owned.path().display()
            )
            .into_bytes();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [
                fixture.control.join("lib-dependency.json"),
                fixture.control.join("lib-dependency"),
                fixture
                    .donor
                    .join(format!("debug/deps/libdependency-{HASH:016x}.rlib")),
                fixture.source.path().join("lib.rs"),
            ]
            .map(|path| {
                let bytes = fs::read(&path).expect("retained input");
                (path, bytes)
            });
            let result = seed(
                &fixture.donor,
                &fixture.worker,
                &workspace_path,
                &[fixture.source.path().to_path_buf()],
            );
            assert_eq!(
                result.expect_err("no admitted payload").to_string(),
                "no relocatable dependency units"
            );
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            for (path, bytes) in retained {
                assert_eq!(fs::read(path).expect("retained input"), bytes);
            }
            assert_eq!(
                fs::read(&fixture.depinfo).expect("retained control"),
                document
            );
            assert_eq!(
                fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG"))
                    .expect_err("no donor tag publication")
                    .kind(),
                ErrorKind::NotFound
            );
        }

        #[cfg(unix)]
        #[test]
        fn refuses_source_free_depinfo() {
            let fixture = admission_fixture(HASH);
            let document =
                format!("{}:", fixture.source.path().join("lib.rs").display()).into_bytes();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [
                fixture.control.join("lib-dependency.json"),
                fixture.control.join("lib-dependency"),
                fixture
                    .donor
                    .join(format!("debug/deps/libdependency-{HASH:016x}.rlib")),
                fixture.source.path().join("lib.rs"),
            ]
            .map(|path| {
                let bytes = fs::read(&path).expect("retained input");
                (path, bytes)
            });
            let result = seed(
                &fixture.donor,
                &fixture.worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            );
            let error = result.expect_err("invalid control");
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "depinfo contains no source rules");
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            for (path, bytes) in retained {
                assert_eq!(fs::read(path).expect("retained input"), bytes);
            }
            assert_eq!(
                fs::read(&fixture.depinfo).expect("retained control"),
                document
            );
            assert_eq!(
                fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG"))
                    .expect_err("no donor tag publication")
                    .kind(),
                ErrorKind::NotFound
            );
        }

        #[cfg(unix)]
        #[test]
        fn refuses_nonregular_library_control() {
            let fixture = admission_fixture(HASH);
            let control = fixture.control.join("lib-dependency.json");
            let original = fs::read(&control).expect("original control");
            fs::remove_file(&control).expect("remove regular control");
            fs::create_dir_all(&control).expect("directory control");
            let retained_control = control.join("retained");
            fs::write(&retained_control, &original).expect("retain original");
            let depinfo = fs::read(&fixture.depinfo).expect("depinfo frame");
            let library = fixture
                .donor
                .join(format!("debug/deps/libdependency-{HASH:016x}.rlib"));
            let payload = fs::read(&library).expect("payload frame");
            let result = seed(
                &fixture.donor,
                &fixture.worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            );
            let error = result.expect_err("nonregular control refused");
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "control must be a regular file");
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no published target")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(
                fs::read(retained_control).expect("original control retained"),
                original
            );
            assert_eq!(
                fs::read(&fixture.depinfo).expect("depinfo retained"),
                depinfo
            );
            assert_eq!(fs::read(library).expect("payload retained"), payload);
            assert_eq!(
                fs::read(fixture.source.path().join("lib.rs")).expect("source retained"),
                b"pub fn value() -> u8 { 7 }"
            );
            assert_eq!(
                fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG"))
                    .expect_err("no donor tag publication")
                    .kind(),
                ErrorKind::NotFound
            );
            assert!(
                fs::symlink_metadata(control)
                    .expect("control kind retained")
                    .is_dir()
            );
        }

        #[cfg(unix)]
        #[test]
        fn refuses_symlinked_library_control() {
            let fixture = admission_fixture(HASH);
            let control = fixture.control.join("lib-dependency.json");
            let original = fs::read(&control).expect("original control");
            let retained_control = fixture.control.join("original.json");
            fs::rename(&control, &retained_control).expect("retain original");
            symlink(&retained_control, &control).expect("control alias");
            let depinfo = fs::read(&fixture.depinfo).expect("depinfo frame");
            let library = fixture
                .donor
                .join(format!("debug/deps/libdependency-{HASH:016x}.rlib"));
            let payload = fs::read(&library).expect("payload frame");
            let result = seed(
                &fixture.donor,
                &fixture.worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            );
            let error = result.expect_err("nonregular control refused");
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "control must be a regular file");
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no published target")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(
                fs::read(retained_control).expect("original control retained"),
                original
            );
            assert_eq!(
                fs::read(&fixture.depinfo).expect("depinfo retained"),
                depinfo
            );
            assert_eq!(fs::read(library).expect("payload retained"), payload);
            assert_eq!(
                fs::read(fixture.source.path().join("lib.rs")).expect("source retained"),
                b"pub fn value() -> u8 { 7 }"
            );
            assert_eq!(
                fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG"))
                    .expect_err("no donor tag publication")
                    .kind(),
                ErrorKind::NotFound
            );
            assert!(
                fs::symlink_metadata(control)
                    .expect("control kind retained")
                    .is_symlink()
            );
        }

        #[test]
        fn refuses_exact_control_aggregate_exhaustion() {
            let fixture = control_budget_fixture(0);
            let allowed = [fixture.immutable.path().to_path_buf()];
            let control_before = fs::read(&fixture.control).expect("control before");
            let depinfo = fixture
                .donor
                .join("debug/deps/dependency-000000000000abcd.d");
            let depinfo_before = fs::read(&depinfo).expect("depinfo before");

            let result = seed(&fixture.donor, &fixture.worker, &fixture.root, &allowed);

            assert_eq!(
                result.expect_err("control admission").to_string(),
                "dependency aggregate control bytes exhausted"
            );
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("worker absent")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(
                fs::read(&fixture.control).expect("donor control"),
                control_before
            );
            assert_eq!(
                fs::read(depinfo).expect("depinfo preserved"),
                depinfo_before
            );
            assert_eq!(
                fs::read(
                    fixture
                        .donor
                        .join("debug/deps/libdependency-000000000000abcd.rlib")
                )
                .expect("donor library"),
                b"dependency"
            );
            assert!(
                fs::symlink_metadata(&fixture.root)
                    .expect("root retained")
                    .is_dir()
            );
            assert!(
                fs::symlink_metadata(&fixture.donor)
                    .expect("donor retained")
                    .is_dir()
            );
            assert_eq!(
                fs::symlink_metadata(fixture.worker.join("CACHEDIR.TAG"))
                    .expect_err("no worker tag")
                    .kind(),
                ErrorKind::NotFound
            );
        }

        #[test]
        fn refuses_individual_control_ceiling_plus_one() {
            let fixture = control_budget_fixture(1);
            let allowed = [fixture.immutable.path().to_path_buf()];
            let control_before = fs::read(&fixture.control).expect("control before");
            let depinfo = fixture
                .donor
                .join("debug/deps/dependency-000000000000abcd.d");
            let depinfo_before = fs::read(&depinfo).expect("depinfo before");

            let result = seed(&fixture.donor, &fixture.worker, &fixture.root, &allowed);

            assert_eq!(
                result.expect_err("control admission").to_string(),
                "control exceeds read bound"
            );
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("worker absent")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(
                fs::read(&fixture.control).expect("donor control"),
                control_before
            );
            assert_eq!(
                fs::read(depinfo).expect("depinfo preserved"),
                depinfo_before
            );
            assert_eq!(
                fs::read(
                    fixture
                        .donor
                        .join("debug/deps/libdependency-000000000000abcd.rlib")
                )
                .expect("donor library"),
                b"dependency"
            );
            assert!(
                fs::symlink_metadata(&fixture.root)
                    .expect("root retained")
                    .is_dir()
            );
            assert!(
                fs::symlink_metadata(&fixture.donor)
                    .expect("donor retained")
                    .is_dir()
            );
            assert_eq!(
                fs::symlink_metadata(fixture.worker.join("CACHEDIR.TAG"))
                    .expect_err("no worker tag")
                    .kind(),
                ErrorKind::NotFound
            );
        }

        #[test]
        fn admits_exact_aggregate_control_bytes() {
            let bytes: &[u8] = b"control";
            let fixture = admission_fixture(HASH);
            let limit: usize = 8 * 1024 * 1024;
            let controls = [
                fixture.control.join("lib-dependency.json"),
                fixture.control.join("lib-dependency"),
            ];
            let controls_before = controls.map(|path| {
                let control_bytes = fs::read(&path).expect("control frame");
                (path, control_bytes)
            });
            let depinfo = fs::read(&fixture.depinfo).expect("depinfo frame");
            let charged = depinfo.len()
                + 2 * controls_before
                    .iter()
                    .map(|control| control.1.len())
                    .sum::<usize>();
            let opaque = fixture.control.join("output-lib-dependency");
            let mut expected =
                vec![0; limit.checked_sub(charged).expect("room for opaque control")];
            expected
                .get_mut(..bytes.len())
                .expect("generated prefix fits")
                .copy_from_slice(bytes);
            fs::write(&opaque, &expected).expect("opaque control");
            let library = fixture
                .donor
                .join("debug/deps/libdependency-dddddddddddddddd.rlib");
            let payload = fs::read(&library).expect("payload frame");
            let result = seed(
                &fixture.donor,
                &fixture.worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            );
            result.expect("exact aggregate admitted");
            assert_eq!(
                fs::read(
                    fixture.worker.join(
                        "debug/.fingerprint/dependency-dddddddddddddddd/output-lib-dependency"
                    )
                )
                .expect("private opaque copy"),
                expected
            );
            assert_eq!(
                fs::read(
                    fixture
                        .worker
                        .join("debug/deps/libdependency-dddddddddddddddd.rlib")
                )
                .expect("private library"),
                payload
            );
            assert_eq!(
                fs::read(
                    fixture
                        .worker
                        .join("debug/deps/dependency-dddddddddddddddd.d")
                )
                .expect("private depinfo"),
                depinfo
            );
            assert_eq!(
                fs::read(fixture.worker.join("CACHEDIR.TAG")).expect("private tag"),
                b"Signature: 8a477f597d28d172789f06886806bc55\n"
            );
            for control in &controls_before {
                let path = &control.0;
                let expected_bytes = &control.1;
                let relative = path.strip_prefix(&fixture.donor).expect("relative control");
                assert_eq!(
                    fs::read(fixture.worker.join(relative)).expect("private control"),
                    *expected_bytes
                );
            }
            for (path, expected_bytes) in controls_before {
                assert_eq!(fs::read(path).expect("unchanged control"), expected_bytes);
            }
            assert_eq!(fs::read(opaque).expect("unchanged opaque"), expected);
            assert_eq!(fs::read(library).expect("unchanged library"), payload);
            assert_eq!(
                fs::read(&fixture.depinfo).expect("unchanged depinfo"),
                depinfo
            );
            assert_eq!(
                fs::read(fixture.source.path().join("lib.rs")).expect("unchanged source"),
                b"pub fn value() -> u8 { 7 }"
            );
            assert_eq!(
                fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG"))
                    .expect_err("no donor tag publication")
                    .kind(),
                ErrorKind::NotFound
            );
        }

        #[test]
        fn refuses_aggregate_control_byte_after_ceiling() {
            let bytes: &[u8] = b"control";
            let fixture = admission_fixture(HASH);
            let limit: usize = 8 * 1024 * 1024;
            let controls = [
                fixture.control.join("lib-dependency.json"),
                fixture.control.join("lib-dependency"),
            ];
            let controls_before = controls.map(|path| {
                let control_bytes = fs::read(&path).expect("control frame");
                (path, control_bytes)
            });
            let depinfo = fs::read(&fixture.depinfo).expect("depinfo frame");
            let charged = depinfo.len()
                + 2 * controls_before
                    .iter()
                    .map(|control| control.1.len())
                    .sum::<usize>();
            let opaque = fixture.control.join("output-lib-dependency");
            let mut expected =
                vec![0; limit.checked_sub(charged).expect("room for opaque control") + 1];
            expected
                .get_mut(..bytes.len())
                .expect("generated prefix fits")
                .copy_from_slice(bytes);
            fs::write(&opaque, &expected).expect("opaque control");
            let library = fixture
                .donor
                .join("debug/deps/libdependency-dddddddddddddddd.rlib");
            let payload = fs::read(&library).expect("payload frame");
            let result = seed(
                &fixture.donor,
                &fixture.worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            );
            assert_eq!(
                result.expect_err("one byte beyond aggregate").to_string(),
                "dependency aggregate control bytes exhausted"
            );
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no worker")
                    .kind(),
                ErrorKind::NotFound
            );
            for (path, expected_bytes) in controls_before {
                assert_eq!(fs::read(path).expect("unchanged control"), expected_bytes);
            }
            assert_eq!(fs::read(opaque).expect("unchanged opaque"), expected);
            assert_eq!(fs::read(library).expect("unchanged library"), payload);
            assert_eq!(
                fs::read(&fixture.depinfo).expect("unchanged depinfo"),
                depinfo
            );
            assert_eq!(
                fs::read(fixture.source.path().join("lib.rs")).expect("unchanged source"),
                b"pub fn value() -> u8 { 7 }"
            );
            assert_eq!(
                fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG"))
                    .expect_err("no donor tag publication")
                    .kind(),
                ErrorKind::NotFound
            );
        }

        #[test]
        fn refuses_identity_control_after_exhausting_aggregate() {
            let bytes: &[u8] = b"control";
            let fixture = admission_fixture(HASH);
            let limit: usize = 8 * 1024 * 1024;
            let depinfo = fs::read(&fixture.depinfo).expect("depinfo frame");
            let control = fixture.control.join("lib-dependency.json");
            let identity = fixture.control.join("lib-dependency");
            let mut identity_bytes = bytes.to_vec();
            identity_bytes.push(b'x');
            let remaining = 0;
            let json_length = limit
                .checked_sub(0)
                .expect("depinfo charge")
                .checked_sub(remaining)
                .expect("identity remainder");
            let mut json = vec![b' '; json_length];
            let prefix = b"{\"deps\":[]}";
            json.get_mut(..prefix.len())
                .expect("JSON room")
                .copy_from_slice(prefix);
            fs::write(&control, &json).expect("padded JSON");
            fs::write(&identity, &identity_bytes).expect("identity stimulus");
            let library = fixture
                .donor
                .join("debug/deps/libdependency-dddddddddddddddd.rlib");
            let payload = fs::read(&library).expect("payload frame");
            let result = seed(
                &fixture.donor,
                &fixture.worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            );
            assert_eq!(
                result
                    .expect_err("identity exceeds remaining aggregate")
                    .to_string(),
                "dependency aggregate control bytes exhausted"
            );
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no private root")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(
                fs::symlink_metadata(fixture.worker.join("CACHEDIR.TAG"))
                    .expect_err("no private tag")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(fs::read(control).expect("JSON retained"), json);
            assert_eq!(
                fs::read(identity).expect("identity retained"),
                identity_bytes
            );
            assert_eq!(fs::read(library).expect("library retained"), payload);
            assert_eq!(
                fs::read(&fixture.depinfo).expect("depinfo retained"),
                depinfo
            );
            assert_eq!(
                fs::read(fixture.source.path().join("lib.rs")).expect("source retained"),
                b"pub fn value() -> u8 { 7 }"
            );
            assert_eq!(
                fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG"))
                    .expect_err("no donor tag")
                    .kind(),
                ErrorKind::NotFound
            );
            assert!(
                fs::symlink_metadata(&fixture.donor)
                    .expect("donor retained")
                    .is_dir()
            );
            assert!(
                fs::symlink_metadata(fixture.owned.path())
                    .expect("workspace retained")
                    .is_dir()
            );
        }

        #[test]
        fn refuses_identity_control_with_one_byte_short_aggregate() {
            let bytes: &[u8] = b"control";
            let fixture = admission_fixture(HASH);
            let limit: usize = 8 * 1024 * 1024;
            let depinfo = fs::read(&fixture.depinfo).expect("depinfo frame");
            let control = fixture.control.join("lib-dependency.json");
            let identity = fixture.control.join("lib-dependency");
            let mut identity_bytes = bytes.to_vec();
            identity_bytes.push(b'x');
            let remaining = identity_bytes
                .len()
                .checked_sub(1)
                .expect("nonempty identity");
            let json_length = limit
                .checked_sub(0)
                .expect("depinfo charge")
                .checked_sub(remaining)
                .expect("identity remainder");
            let mut json = vec![b' '; json_length];
            let prefix = b"{\"deps\":[]}";
            json.get_mut(..prefix.len())
                .expect("JSON room")
                .copy_from_slice(prefix);
            fs::write(&control, &json).expect("padded JSON");
            fs::write(&identity, &identity_bytes).expect("identity stimulus");
            let library = fixture
                .donor
                .join("debug/deps/libdependency-dddddddddddddddd.rlib");
            let payload = fs::read(&library).expect("payload frame");
            let result = seed(
                &fixture.donor,
                &fixture.worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            );
            assert_eq!(
                result
                    .expect_err("identity exceeds remaining aggregate")
                    .to_string(),
                "dependency aggregate control bytes exhausted"
            );
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no private root")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(
                fs::symlink_metadata(fixture.worker.join("CACHEDIR.TAG"))
                    .expect_err("no private tag")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(fs::read(control).expect("JSON retained"), json);
            assert_eq!(
                fs::read(identity).expect("identity retained"),
                identity_bytes
            );
            assert_eq!(fs::read(library).expect("library retained"), payload);
            assert_eq!(
                fs::read(&fixture.depinfo).expect("depinfo retained"),
                depinfo
            );
            assert_eq!(
                fs::read(fixture.source.path().join("lib.rs")).expect("source retained"),
                b"pub fn value() -> u8 { 7 }"
            );
            assert_eq!(
                fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG"))
                    .expect_err("no donor tag")
                    .kind(),
                ErrorKind::NotFound
            );
            assert!(
                fs::symlink_metadata(&fixture.donor)
                    .expect("donor retained")
                    .is_dir()
            );
            assert!(
                fs::symlink_metadata(fixture.owned.path())
                    .expect("workspace retained")
                    .is_dir()
            );
        }

        #[test]
        fn refuses_a_missing_indexed_fingerprint() {
            let fixture = admission_fixture(HASH);
            let before = fs::read(&fixture.depinfo).expect("depinfo before refusal");
            fs::remove_dir_all(&fixture.control).expect("remove fingerprint");
            let result = seed(
                &fixture.donor,
                &fixture.worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            );
            assert_eq!(
                result.expect_err("refused admission").to_string(),
                "missing Cargo fingerprint"
            );
            assert_eq!(
                fs::symlink_metadata(fixture.worker)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(
                fs::read(&fixture.depinfo).expect("depinfo retained"),
                before
            );
            assert_eq!(
                fs::read(fixture.source.path().join("lib.rs")).expect("source retained"),
                b"pub fn value() -> u8 { 7 }"
            );
        }

        #[test]
        fn refuses_an_ambiguous_indexed_fingerprint() {
            let fixture = admission_fixture(HASH);
            let before = fs::read(&fixture.depinfo).expect("depinfo before refusal");
            let duplicate = fixture
                .donor
                .join("debug/.fingerprint/other-dddddddddddddddd");
            fs::create_dir_all(&duplicate).expect("second fingerprint directory");
            let result = seed(
                &fixture.donor,
                &fixture.worker,
                fixture.owned.path(),
                &[fixture.source.path().to_path_buf()],
            );
            assert_eq!(
                result.expect_err("refused admission").to_string(),
                "ambiguous Cargo fingerprint"
            );
            assert_eq!(
                fs::symlink_metadata(fixture.worker)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(
                fs::read(&fixture.depinfo).expect("depinfo retained"),
                before
            );
            assert_eq!(
                fs::read(fixture.source.path().join("lib.rs")).expect("source retained"),
                b"pub fn value() -> u8 { 7 }"
            );
        }

        #[test]
        fn copies_every_indexed_unit() {
            let count: u16 = 300;
            let fixture = copies_every_indexed_unit_fixture(300);
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let worker = fixture.worker.clone();
            let immutable = fixture.immutable;

            seed(&donor, &worker, &root, &immutable).expect("bounded unique-unit index");
            for index in 0..count {
                let relative = format!("debug/deps/libu{index:07}-{index:016x}.rlib");
                assert_eq!(
                    fs::read(worker.join(&relative)).expect("each admitted unit"),
                    b"dependency"
                );
                assert_eq!(
                    fs::read(donor.join(relative)).expect("donor unchanged"),
                    b"dependency"
                );
            }
        }

        #[test]
        fn copies_immutable_leaf() {
            let bytes: &[u8] = b"original";
            let fixture = copies_immutable_leaf_fixture(b"original");
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let destination = fixture.destination.clone();
            let artifact = fixture.artifact;
            let allowed = fixture.allowed.clone();

            let result = seed(&donor, &destination, &root, &allowed);

            result.expect("eligible leaf beside a workspace test unit");
            assert_eq!(
                fs::read(destination.join("CACHEDIR.TAG")).expect("published target tag"),
                b"Signature: 8a477f597d28d172789f06886806bc55\n"
            );
            assert_eq!(
                fs::symlink_metadata(destination.join("debug/deps/workspace-000000000000abce.d"))
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(
                fs::symlink_metadata(
                    destination.join("debug/.fingerprint/workspace-000000000000abce")
                )
                .expect_err("no published entry")
                .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(
                fs::read(destination.join(artifact)).expect("private copy"),
                bytes
            );
            fs::write(destination.join(artifact), b"changed").expect("private write");
            assert_eq!(
                fs::read(donor.join(artifact)).expect("unchanged donor"),
                bytes
            );
        }

        #[test]
        fn refuses_non_leaf_dependency() {
            let bytes: &[u8] = b"original";
            let fixture = refuses_non_leaf_dependency_fixture(b"original");
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let destination = fixture.destination.clone();
            let artifact = fixture.artifact;
            let allowed = fixture.allowed.clone();

            let result = seed(&donor, &destination, &root, &allowed);
            {
                result.expect_err("foreign input is refused");
                {
                    assert_eq!(
                        fs::symlink_metadata(destination)
                            .expect_err("no published entry")
                            .kind(),
                        ErrorKind::NotFound
                    );
                }
            }
            assert_eq!(
                fs::read(donor.join(artifact)).expect("unchanged donor"),
                bytes
            );
        }

        #[test]
        fn refuses_mutable_leaf() {
            let bytes: &[u8] = b"original";
            let fixture = refuses_mutable_leaf_fixture(b"original");
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let destination = fixture.destination.clone();
            let artifact = fixture.artifact;
            let allowed = fixture.allowed.clone();

            let result = seed(&donor, &destination, &root, &allowed);
            {
                result.expect_err("foreign input is refused");
                {
                    assert_eq!(
                        fs::symlink_metadata(destination)
                            .expect_err("no published entry")
                            .kind(),
                        ErrorKind::NotFound
                    );
                }
            }
            assert_eq!(
                fs::read(donor.join(artifact)).expect("unchanged donor"),
                bytes
            );
        }

        #[test]
        fn preserves_existing_leaf_destination() {
            let bytes: &[u8] = b"original";
            let fixture = preserves_existing_leaf_destination_fixture(b"original");
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let destination = fixture.destination.clone();
            let artifact = fixture.artifact;
            let allowed = fixture.allowed.clone();

            let result = seed(&donor, &destination, &root, &allowed);
            {
                result.expect_err("foreign input is refused");
                {
                    assert_eq!(fs::read(&destination).expect("preserved"), b"preserved");
                }
            }
            assert_eq!(
                fs::read(donor.join(artifact)).expect("unchanged donor"),
                bytes
            );
        }

        #[test]
        fn refuses_mutable_non_leaf() {
            let bytes: &[u8] = b"original";
            let fixture = refuses_mutable_non_leaf_fixture(b"original");
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let destination = fixture.destination.clone();
            let artifact = fixture.artifact;
            let allowed = fixture.allowed.clone();

            let result = seed(&donor, &destination, &root, &allowed);
            {
                result.expect_err("foreign input is refused");
                {
                    assert_eq!(
                        fs::symlink_metadata(destination)
                            .expect_err("no published entry")
                            .kind(),
                        ErrorKind::NotFound
                    );
                }
            }
            assert_eq!(
                fs::read(donor.join(artifact)).expect("unchanged donor"),
                bytes
            );
        }

        #[test]
        fn preserves_existing_non_leaf_destination() {
            let bytes: &[u8] = b"original";
            let fixture = preserves_existing_non_leaf_destination_fixture(b"original");
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let destination = fixture.destination.clone();
            let artifact = fixture.artifact;
            let allowed = fixture.allowed.clone();

            let result = seed(&donor, &destination, &root, &allowed);
            {
                result.expect_err("foreign input is refused");
                {
                    assert_eq!(fs::read(&destination).expect("preserved"), b"preserved");
                }
            }
            assert_eq!(
                fs::read(donor.join(artifact)).expect("unchanged donor"),
                bytes
            );
        }

        #[test]
        fn preserves_existing_mutable_leaf_destination() {
            let bytes: &[u8] = b"original";
            let fixture = preserves_existing_mutable_leaf_destination_fixture(b"original");
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let destination = fixture.destination.clone();
            let artifact = fixture.artifact;
            let allowed = fixture.allowed.clone();

            let result = seed(&donor, &destination, &root, &allowed);
            {
                result.expect_err("foreign input is refused");
                {
                    assert_eq!(fs::read(&destination).expect("preserved"), b"preserved");
                }
            }
            assert_eq!(
                fs::read(donor.join(artifact)).expect("unchanged donor"),
                bytes
            );
        }

        #[test]
        fn preserves_existing_mutable_non_leaf_destination() {
            let bytes: &[u8] = b"original";
            let fixture = preserves_existing_mutable_non_leaf_destination_fixture(b"original");
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let destination = fixture.destination.clone();
            let artifact = fixture.artifact;
            let allowed = fixture.allowed.clone();

            let result = seed(&donor, &destination, &root, &allowed);
            {
                result.expect_err("foreign input is refused");
                {
                    assert_eq!(fs::read(&destination).expect("preserved"), b"preserved");
                }
            }
            assert_eq!(
                fs::read(donor.join(artifact)).expect("unchanged donor"),
                bytes
            );
        }

        #[test]
        fn refuses_an_empty_known_non_library_target() {
            let fixture = admission_fixture(HASH);
            let rejected = fixture.control.join("bin-.json");
            fs::rename(fixture.control.join("lib-dependency.json"), &rejected)
                .expect("non-library control");
            fs::rename(
                fixture.control.join("lib-dependency"),
                rejected.with_extension(""),
            )
            .expect("non-library digest");
            let before = fs::read(&rejected).expect("control before refusal");
            let result = seed(&fixture.donor, &fixture.worker, fixture.owned.path(), &[]);
            assert_eq!(
                result.expect_err("refused admission").to_string(),
                "unknown non-library unit control"
            );
            assert_eq!(
                fs::symlink_metadata(fixture.worker)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(fs::read(&rejected).expect("control retained"), before);
            assert_eq!(
                fs::read(fixture.source.path().join("lib.rs")).expect("source retained"),
                b"pub fn value() -> u8 { 7 }"
            );
        }

        #[test]
        fn refuses_an_invalid_known_non_library_target() {
            let fixture = admission_fixture(HASH);
            let rejected = fixture.control.join("test-bin-a.b.json");
            fs::rename(fixture.control.join("lib-dependency.json"), &rejected)
                .expect("non-library control");
            fs::rename(
                fixture.control.join("lib-dependency"),
                rejected.with_extension(""),
            )
            .expect("non-library digest");
            let before = fs::read(&rejected).expect("control before refusal");
            let result = seed(&fixture.donor, &fixture.worker, fixture.owned.path(), &[]);
            assert_eq!(
                result.expect_err("refused admission").to_string(),
                "unknown non-library unit control"
            );
            assert_eq!(
                fs::symlink_metadata(fixture.worker)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(fs::read(&rejected).expect("control retained"), before);
            assert_eq!(
                fs::read(fixture.source.path().join("lib.rs")).expect("source retained"),
                b"pub fn value() -> u8 { 7 }"
            );
        }

        #[test]
        fn excludes_workspace_test_library() {
            let fixture = excludes_workspace_test_library_fixture();
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let worker = fixture.worker.clone();
            let plain = &fixture.plain;
            let workspace = &fixture.workspace;
            let consumer = &fixture.consumer;
            let control_root = fixture.control_root.clone();
            let name = fixture.name;

            let result = seed(
                &donor,
                &worker,
                &root,
                &[plain.path().to_path_buf(), consumer.path().to_path_buf()],
            );

            result.expect("independent dependency retained");
            assert_eq!(
                fs::read(worker.join("CACHEDIR.TAG")).expect("published target tag"),
                b"Signature: 8a477f597d28d172789f06886806bc55\n"
            );
            assert_eq!(
                fs::read(worker.join("debug/deps/libplain-dddddddddddddddd.rlib"))
                    .expect("plain dependency"),
                b"dependency"
            );
            for artifact in ["workspace-cccccccccccccccc", "consumer-aaaaaaaaaaaaaaaa"] {
                assert_eq!(
                    fs::symlink_metadata(worker.join(format!("debug/deps/lib{artifact}.rlib")))
                        .expect_err("no published entry")
                        .kind(),
                    ErrorKind::NotFound
                );
            }
            fs::write(
                worker.join("debug/deps/libplain-dddddddddddddddd.rlib"),
                b"private",
            )
            .expect("private write");
            assert_eq!(
                fs::read(donor.join("debug/deps/libplain-dddddddddddddddd.rlib"))
                    .expect("donor preserved"),
                b"dependency"
            );
            assert!(workspace.path().join("lib.rs").exists());
            assert!(control_root.join(format!("{name}.json")).exists());
        }

        #[test]
        fn excludes_workspace_binary() {
            let fixture = excludes_workspace_binary_fixture();
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let worker = fixture.worker.clone();
            let plain = &fixture.plain;
            let workspace = &fixture.workspace;
            let consumer = &fixture.consumer;
            let control_root = fixture.control_root.clone();
            let name = fixture.name;

            let result = seed(
                &donor,
                &worker,
                &root,
                &[plain.path().to_path_buf(), consumer.path().to_path_buf()],
            );

            result.expect("independent dependency retained");
            assert_eq!(
                fs::read(worker.join("CACHEDIR.TAG")).expect("published target tag"),
                b"Signature: 8a477f597d28d172789f06886806bc55\n"
            );
            assert_eq!(
                fs::read(worker.join("debug/deps/libplain-dddddddddddddddd.rlib"))
                    .expect("plain dependency"),
                b"dependency"
            );
            for artifact in ["workspace-cccccccccccccccc", "consumer-aaaaaaaaaaaaaaaa"] {
                assert_eq!(
                    fs::symlink_metadata(worker.join(format!("debug/deps/lib{artifact}.rlib")))
                        .expect_err("no published entry")
                        .kind(),
                    ErrorKind::NotFound
                );
            }
            fs::write(
                worker.join("debug/deps/libplain-dddddddddddddddd.rlib"),
                b"private",
            )
            .expect("private write");
            assert_eq!(
                fs::read(donor.join("debug/deps/libplain-dddddddddddddddd.rlib"))
                    .expect("donor preserved"),
                b"dependency"
            );
            assert!(workspace.path().join("lib.rs").exists());
            assert!(control_root.join(format!("{name}.json")).exists());
        }

        #[test]
        fn excludes_workspace_test_binary() {
            let fixture = excludes_workspace_test_binary_fixture();
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let worker = fixture.worker.clone();
            let plain = &fixture.plain;
            let workspace = &fixture.workspace;
            let consumer = &fixture.consumer;
            let control_root = fixture.control_root.clone();
            let name = fixture.name;

            let result = seed(
                &donor,
                &worker,
                &root,
                &[plain.path().to_path_buf(), consumer.path().to_path_buf()],
            );

            result.expect("independent dependency retained");
            assert_eq!(
                fs::read(worker.join("CACHEDIR.TAG")).expect("published target tag"),
                b"Signature: 8a477f597d28d172789f06886806bc55\n"
            );
            assert_eq!(
                fs::read(worker.join("debug/deps/libplain-dddddddddddddddd.rlib"))
                    .expect("plain dependency"),
                b"dependency"
            );
            for artifact in ["workspace-cccccccccccccccc", "consumer-aaaaaaaaaaaaaaaa"] {
                assert_eq!(
                    fs::symlink_metadata(worker.join(format!("debug/deps/lib{artifact}.rlib")))
                        .expect_err("no published entry")
                        .kind(),
                    ErrorKind::NotFound
                );
            }
            fs::write(
                worker.join("debug/deps/libplain-dddddddddddddddd.rlib"),
                b"private",
            )
            .expect("private write");
            assert_eq!(
                fs::read(donor.join("debug/deps/libplain-dddddddddddddddd.rlib"))
                    .expect("donor preserved"),
                b"dependency"
            );
            assert!(workspace.path().join("lib.rs").exists());
            assert!(control_root.join(format!("{name}.json")).exists());
        }

        #[test]
        fn excludes_workspace_integration_test() {
            let fixture = excludes_workspace_integration_test_fixture();
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let worker = fixture.worker.clone();
            let plain = &fixture.plain;
            let workspace = &fixture.workspace;
            let consumer = &fixture.consumer;
            let control_root = fixture.control_root.clone();
            let name = fixture.name;

            let result = seed(
                &donor,
                &worker,
                &root,
                &[plain.path().to_path_buf(), consumer.path().to_path_buf()],
            );

            result.expect("independent dependency retained");
            assert_eq!(
                fs::read(worker.join("CACHEDIR.TAG")).expect("published target tag"),
                b"Signature: 8a477f597d28d172789f06886806bc55\n"
            );
            assert_eq!(
                fs::read(worker.join("debug/deps/libplain-dddddddddddddddd.rlib"))
                    .expect("plain dependency"),
                b"dependency"
            );
            for artifact in ["workspace-cccccccccccccccc", "consumer-aaaaaaaaaaaaaaaa"] {
                assert_eq!(
                    fs::symlink_metadata(worker.join(format!("debug/deps/lib{artifact}.rlib")))
                        .expect_err("no published entry")
                        .kind(),
                    ErrorKind::NotFound
                );
            }
            fs::write(
                worker.join("debug/deps/libplain-dddddddddddddddd.rlib"),
                b"private",
            )
            .expect("private write");
            assert_eq!(
                fs::read(donor.join("debug/deps/libplain-dddddddddddddddd.rlib"))
                    .expect("donor preserved"),
                b"dependency"
            );
            assert!(workspace.path().join("lib.rs").exists());
            assert!(control_root.join(format!("{name}.json")).exists());
        }

        #[test]
        fn excludes_workspace_example() {
            let fixture = excludes_workspace_example_fixture();
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let worker = fixture.worker.clone();
            let plain = &fixture.plain;
            let workspace = &fixture.workspace;
            let consumer = &fixture.consumer;
            let control_root = fixture.control_root.clone();
            let name = fixture.name;

            let result = seed(
                &donor,
                &worker,
                &root,
                &[plain.path().to_path_buf(), consumer.path().to_path_buf()],
            );

            result.expect("independent dependency retained");
            assert_eq!(
                fs::read(worker.join("CACHEDIR.TAG")).expect("published target tag"),
                b"Signature: 8a477f597d28d172789f06886806bc55\n"
            );
            assert_eq!(
                fs::read(worker.join("debug/deps/libplain-dddddddddddddddd.rlib"))
                    .expect("plain dependency"),
                b"dependency"
            );
            for artifact in ["workspace-cccccccccccccccc", "consumer-aaaaaaaaaaaaaaaa"] {
                assert_eq!(
                    fs::symlink_metadata(worker.join(format!("debug/deps/lib{artifact}.rlib")))
                        .expect_err("no published entry")
                        .kind(),
                    ErrorKind::NotFound
                );
            }
            fs::write(
                worker.join("debug/deps/libplain-dddddddddddddddd.rlib"),
                b"private",
            )
            .expect("private write");
            assert_eq!(
                fs::read(donor.join("debug/deps/libplain-dddddddddddddddd.rlib"))
                    .expect("donor preserved"),
                b"dependency"
            );
            assert!(workspace.path().join("lib.rs").exists());
            assert!(control_root.join(format!("{name}.json")).exists());
        }

        #[test]
        fn refuses_unknown_workspace_target() {
            let fixture = refuses_unknown_workspace_target_fixture();
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let worker = fixture.worker.clone();
            let plain = &fixture.plain;
            let workspace = &fixture.workspace;
            let consumer = &fixture.consumer;
            let control_root = fixture.control_root.clone();
            let name = fixture.name;

            let result = seed(
                &donor,
                &worker,
                &root,
                &[plain.path().to_path_buf(), consumer.path().to_path_buf()],
            );

            assert_eq!(result.expect_err("refused control").to_string(), {
                "unknown non-library unit control"
            });
            assert_eq!(
                fs::symlink_metadata(worker)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            assert!(workspace.path().join("lib.rs").exists());
            assert!(control_root.join(format!("{name}.json")).exists());
        }

        #[test]
        fn refuses_ambiguous_workspace_target() {
            let fixture = refuses_ambiguous_workspace_target_fixture();
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let worker = fixture.worker.clone();
            let plain = &fixture.plain;
            let workspace = &fixture.workspace;
            let consumer = &fixture.consumer;
            let control_root = fixture.control_root.clone();
            let name = fixture.name;

            let result = seed(
                &donor,
                &worker,
                &root,
                &[plain.path().to_path_buf(), consumer.path().to_path_buf()],
            );

            assert_eq!(result.expect_err("refused control").to_string(), {
                "ambiguous non-library unit control"
            });
            assert_eq!(
                fs::symlink_metadata(worker)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            assert!(workspace.path().join("lib.rs").exists());
            assert!(control_root.join(format!("{name}.json")).exists());
        }

        #[test]
        fn refuses_short_dependency_tuple() {
            let fixture = refuses_short_dependency_tuple_fixture();
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let destination = fixture.destination.clone();
            let origin = &fixture.origin;
            let consumer = &fixture.consumer;
            let fingerprint = fixture.fingerprint.clone();
            let expected = fixture.expected.clone();

            let result = seed(&donor, &destination, &root, &{
                vec![origin.path().to_path_buf(), consumer.path().to_path_buf()]
            });

            result.expect_err("foreign input is refused");
            assert_eq!(
                fs::symlink_metadata(destination)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(
                fs::read(fingerprint.join("lib-consumer")).expect("unchanged identity"),
                expected
            );
            assert_eq!(
                fs::read(donor.join("debug/deps/libconsumer-aaaaaaaaaaaaaaaa.rlib"))
                    .expect("unchanged donor"),
                b"dependency"
            );
        }

        #[test]
        fn refuses_nonnumeric_dependency_reference() {
            let fixture = refuses_nonnumeric_dependency_reference_fixture();
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let destination = fixture.destination.clone();
            let origin = &fixture.origin;
            let consumer = &fixture.consumer;
            let fingerprint = fixture.fingerprint.clone();
            let expected = fixture.expected.clone();

            let result = seed(&donor, &destination, &root, &{
                vec![origin.path().to_path_buf(), consumer.path().to_path_buf()]
            });

            result.expect_err("foreign input is refused");
            assert_eq!(
                fs::symlink_metadata(destination)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(
                fs::read(fingerprint.join("lib-consumer")).expect("unchanged identity"),
                expected
            );
            assert_eq!(
                fs::read(donor.join("debug/deps/libconsumer-aaaaaaaaaaaaaaaa.rlib"))
                    .expect("unchanged donor"),
                b"dependency"
            );
        }

        #[test]
        fn refuses_invalid_unit_identity() {
            let fixture = refuses_invalid_unit_identity_fixture();
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let destination = fixture.destination.clone();
            let origin = &fixture.origin;
            let consumer = &fixture.consumer;
            let fingerprint = fixture.fingerprint.clone();
            let expected = fixture.expected.clone();

            let result = seed(&donor, &destination, &root, &{
                vec![origin.path().to_path_buf(), consumer.path().to_path_buf()]
            });

            result.expect_err("foreign input is refused");
            assert_eq!(
                fs::symlink_metadata(destination)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(
                fs::read(fingerprint.join("lib-consumer")).expect("unchanged identity"),
                expected
            );
            assert_eq!(
                fs::read(donor.join("debug/deps/libconsumer-aaaaaaaaaaaaaaaa.rlib"))
                    .expect("unchanged donor"),
                b"dependency"
            );
        }

        #[test]
        fn refuses_macro_identity_alias() {
            let fixture = refuses_macro_identity_alias_fixture();
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let destination = fixture.destination.clone();
            let origin = &fixture.origin;
            let consumer = &fixture.consumer;
            let fingerprint = fixture.fingerprint.clone();
            let expected = fixture.expected.clone();

            let result = seed(&donor, &destination, &root, &{
                vec![origin.path().to_path_buf(), consumer.path().to_path_buf()]
            });

            result.expect_err("foreign input is refused");
            assert_eq!(
                fs::symlink_metadata(destination)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(
                fs::read(fingerprint.join("lib-consumer")).expect("unchanged identity"),
                expected
            );
            assert_eq!(
                fs::read(donor.join("debug/deps/libconsumer-aaaaaaaaaaaaaaaa.rlib"))
                    .expect("unchanged donor"),
                b"dependency"
            );
        }

        #[test]
        fn refuses_mutable_identity_alias() {
            let fixture = refuses_mutable_identity_alias_fixture();
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let destination = fixture.destination.clone();
            let consumer = &fixture.consumer;
            let fingerprint = fixture.fingerprint.clone();
            let expected = fixture.expected.clone();

            let result = seed(&donor, &destination, &root, &{
                vec![consumer.path().to_path_buf()]
            });

            result.expect_err("foreign input is refused");
            assert_eq!(
                fs::symlink_metadata(destination)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(
                fs::read(fingerprint.join("lib-consumer")).expect("unchanged identity"),
                expected
            );
            assert_eq!(
                fs::read(donor.join("debug/deps/libconsumer-aaaaaaaaaaaaaaaa.rlib"))
                    .expect("unchanged donor"),
                b"dependency"
            );
        }

        #[test]
        fn refuses_partial_mutable_library_alias() {
            let fixture = refuses_partial_mutable_library_alias_fixture();
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let destination = fixture.destination.clone();
            let consumer = &fixture.consumer;
            let fingerprint = fixture.fingerprint.clone();
            let expected = fixture.expected.clone();

            let result = seed(&donor, &destination, &root, &{
                vec![consumer.path().to_path_buf()]
            });

            result.expect_err("foreign input is refused");
            assert_eq!(
                fs::symlink_metadata(destination)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(
                fs::read(fingerprint.join("lib-consumer")).expect("unchanged identity"),
                expected
            );
            assert_eq!(
                fs::read(donor.join("debug/deps/libconsumer-aaaaaaaaaaaaaaaa.rlib"))
                    .expect("unchanged donor"),
                b"dependency"
            );
        }

        #[test]
        fn refuses_workspace_test_identity_alias() {
            let fixture = refuses_workspace_test_identity_alias_fixture();
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let destination = fixture.destination.clone();
            let consumer = &fixture.consumer;
            let fingerprint = fixture.fingerprint.clone();
            let expected = fixture.expected.clone();

            let result = seed(&donor, &destination, &root, &{
                vec![consumer.path().to_path_buf()]
            });

            result.expect_err("foreign input is refused");
            assert_eq!(
                fs::symlink_metadata(destination)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(
                fs::read(fingerprint.join("lib-consumer")).expect("unchanged identity"),
                expected
            );
            assert_eq!(
                fs::read(donor.join("debug/deps/libconsumer-aaaaaaaaaaaaaaaa.rlib"))
                    .expect("unchanged donor"),
                b"dependency"
            );
        }

        #[test]
        fn copies_immutable_dependency_closure() {
            let fixture = copies_immutable_dependency_closure_fixture();
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let destination = fixture.destination.clone();
            let immutable = fixture.immutable;

            seed(&donor, &destination, &root, &immutable).expect("safe closure");
            for (name, hash) in [
                ("origin", "cccccccccccccccc"),
                ("middle", "bbbbbbbbbbbbbbbb"),
                ("indirect", "aaaaaaaaaaaaaaaa"),
            ] {
                let library = format!("debug/deps/lib{name}-{hash}.rlib");
                assert!(destination.join(library).exists());
            }
            assert_eq!(
                fs::symlink_metadata(
                    destination.join("debug/deps/libmissing-eeeeeeeeeeeeeeee.rlib")
                )
                .expect_err("no published entry")
                .kind(),
                ErrorKind::NotFound
            );
            let plain_library = "debug/deps/libplain-dddddddddddddddd.rlib";
            assert_eq!(
                fs::read(destination.join(plain_library)).expect("retained independent leaf"),
                b"dependency"
            );
            fs::write(destination.join(plain_library), b"private").expect("private write");
            assert_eq!(
                fs::read(donor.join(plain_library)).expect("unchanged donor"),
                b"dependency"
            );
        }

        #[test]
        fn prunes_mutable_dependency_closure() {
            let fixture = prunes_mutable_dependency_closure_fixture();
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let destination = fixture.destination.clone();
            let immutable = fixture.immutable;

            seed(&donor, &destination, &root, &immutable).expect("safe closure");
            for (name, hash) in [
                ("origin", "cccccccccccccccc"),
                ("middle", "bbbbbbbbbbbbbbbb"),
                ("indirect", "aaaaaaaaaaaaaaaa"),
            ] {
                let library = format!("debug/deps/lib{name}-{hash}.rlib");
                assert!(!destination.join(library).exists());
            }
            assert_eq!(
                fs::symlink_metadata(
                    destination.join("debug/deps/libmissing-eeeeeeeeeeeeeeee.rlib")
                )
                .expect_err("no published entry")
                .kind(),
                ErrorKind::NotFound
            );
            let plain_library = "debug/deps/libplain-dddddddddddddddd.rlib";
            assert_eq!(
                fs::read(destination.join(plain_library)).expect("retained independent leaf"),
                b"dependency"
            );
            fs::write(destination.join(plain_library), b"private").expect("private write");
            assert_eq!(
                fs::read(donor.join(plain_library)).expect("unchanged donor"),
                b"dependency"
            );
        }

        #[test]
        fn prunes_macro_dependency_closure() {
            let fixture = prunes_macro_dependency_closure_fixture();
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let destination = fixture.destination.clone();
            let immutable = fixture.immutable;

            seed(&donor, &destination, &root, &immutable).expect("safe closure");
            for (name, hash) in [
                ("origin", "cccccccccccccccc"),
                ("middle", "bbbbbbbbbbbbbbbb"),
                ("indirect", "aaaaaaaaaaaaaaaa"),
            ] {
                let library = format!("debug/deps/lib{name}-{hash}.rlib");
                assert!(!destination.join(library).exists());
            }
            assert_eq!(
                fs::symlink_metadata(
                    destination.join("debug/deps/libmissing-eeeeeeeeeeeeeeee.rlib")
                )
                .expect_err("no published entry")
                .kind(),
                ErrorKind::NotFound
            );
            let plain_library = "debug/deps/libplain-dddddddddddddddd.rlib";
            assert_eq!(
                fs::read(destination.join(plain_library)).expect("retained independent leaf"),
                b"dependency"
            );
            fs::write(destination.join(plain_library), b"private").expect("private write");
            assert_eq!(
                fs::read(donor.join(plain_library)).expect("unchanged donor"),
                b"dependency"
            );
        }

        #[test]
        fn prunes_mutable_macro_dependency_closure() {
            let fixture = prunes_mutable_macro_dependency_closure_fixture();
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let destination = fixture.destination.clone();
            let immutable = fixture.immutable;

            seed(&donor, &destination, &root, &immutable).expect("safe closure");
            for (name, hash) in [
                ("origin", "cccccccccccccccc"),
                ("middle", "bbbbbbbbbbbbbbbb"),
                ("indirect", "aaaaaaaaaaaaaaaa"),
            ] {
                let library = format!("debug/deps/lib{name}-{hash}.rlib");
                assert!(!destination.join(library).exists());
            }
            assert_eq!(
                fs::symlink_metadata(
                    destination.join("debug/deps/libmissing-eeeeeeeeeeeeeeee.rlib")
                )
                .expect_err("no published entry")
                .kind(),
                ErrorKind::NotFound
            );
            let plain_library = "debug/deps/libplain-dddddddddddddddd.rlib";
            assert_eq!(
                fs::read(destination.join(plain_library)).expect("retained independent leaf"),
                b"dependency"
            );
            fs::write(destination.join(plain_library), b"private").expect("private write");
            assert_eq!(
                fs::read(donor.join(plain_library)).expect("unchanged donor"),
                b"dependency"
            );
        }

        #[test]
        fn refuses_unknown_immutable_non_library() {
            let bytes: &[u8] = b"original";
            let fixture = unknown_non_library_fixture(bytes);
            let allowed = [
                fixture.fixture.source.path().to_path_buf(),
                fixture.independent.path().to_path_buf(),
            ];

            let result = seed(
                &fixture.fixture.donor,
                &fixture.fixture.worker,
                fixture.fixture.owned.path(),
                &allowed,
            );

            let error = result.expect_err("missing immutable library control is refused");
            assert_eq!(error.kind(), ErrorKind::NotFound);
            assert_eq!(
                fs::symlink_metadata(&fixture.fixture.worker)
                    .expect_err("worker absent")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(
                fs::read(
                    fixture
                        .fixture
                        .donor
                        .join("debug/deps/libindependent-000000000000abcf.rlib")
                )
                .expect("independent donor"),
                b"dependency"
            );
            assert_eq!(
                fs::read(
                    fixture
                        .fixture
                        .donor
                        .join("debug/deps/libdependency-000000000000abcd.rlib")
                )
                .expect("primary donor"),
                bytes
            );
        }

        #[test]
        #[expect(
            clippy::panic_in_result_fn,
            reason = "direct seed assertions follow fallible filesystem arrangement"
        )]
        fn refuses_floating_zero_in_the_unsigned_package_field() -> io::Result<()> {
            let fixture = admission_fixture(0);
            let source = fixture.source.path();
            let owned = fixture.owned.path();
            let control = fixture.control.join("lib-dependency.json");
            let expected_control = br#"{"deps":[[0.0,"",false,0]]}"#;
            let expected_tag = b"Signature: 8a477f597d28d172789f06886806bc55\n";
            fs::write(&control, expected_control)?;
            fs::write(fixture.donor.join("CACHEDIR.TAG"), expected_tag)?;
            let expected_depinfo = fs::read(&fixture.depinfo)?;
            let expected_identity = fs::read(fixture.control.join("lib-dependency"))?;
            let paths = [
                "debug/deps/dependency-0000000000000000.d",
                "debug/deps/libdependency-0000000000000000.rlib",
                "debug/.fingerprint/dependency-0000000000000000/lib-dependency.json",
                "debug/.fingerprint/dependency-0000000000000000/lib-dependency",
                "CACHEDIR.TAG",
            ];
            let expected_bytes = [
                expected_depinfo,
                b"dependency".to_vec(),
                expected_control.to_vec(),
                expected_identity,
                expected_tag.to_vec(),
            ];
            let directories = [
                ("", 2),
                ("debug", 2),
                ("debug/deps", 2),
                ("debug/.fingerprint", 1),
                ("debug/.fingerprint/dependency-0000000000000000", 2),
            ];
            let immutable = [source.to_path_buf()];

            let result = seed(&fixture.donor, &fixture.worker, owned, &immutable);

            let error = result.expect_err("the malformed dependency tuple refuses publication");
            assert_eq!(
                (error.kind(), error.to_string()),
                (
                    ErrorKind::InvalidData,
                    String::from("unknown Cargo dependency shape")
                ),
            );
            let observed = paths
                .iter()
                .map(|relative| {
                    let path = fixture.donor.join(relative);
                    Ok((fs::read(&path)?, fs::symlink_metadata(path)?.is_file()))
                })
                .collect::<io::Result<Vec<_>>>()?;
            let expected = expected_bytes
                .into_iter()
                .map(|bytes| (bytes, true))
                .collect::<Vec<_>>();
            assert_eq!(observed, expected);
            let tree = directories
                .iter()
                .map(|&(relative, _)| {
                    let path = fixture.donor.join(relative);
                    Ok((
                        fs::symlink_metadata(&path)?.is_dir(),
                        fs::read_dir(path)?.collect::<io::Result<Vec<_>>>()?.len(),
                    ))
                })
                .collect::<io::Result<Vec<_>>>()?;
            assert_eq!(tree, directories.map(|(_, count)| (true, count)));
            assert_eq!(fs::canonicalize(&fixture.donor)?, fixture.donor);
            let source_file = source.join("lib.rs");
            assert_eq!(
                (
                    fs::read(&source_file)?,
                    fs::symlink_metadata(source_file)?.is_file()
                ),
                (b"pub fn value() -> u8 { 7 }".to_vec(), true),
            );
            assert!(fs::symlink_metadata(source)?.is_dir());
            assert_eq!(fs::canonicalize(source)?, source);
            let source_entries = fs::read_dir(source)?
                .map(|entry| entry.map(|directory_entry| directory_entry.file_name()))
                .collect::<io::Result<Vec<_>>>()?;
            assert_eq!(source_entries, [OsString::from("lib.rs")]);
            let owned_entries = fs::read_dir(owned)?
                .map(|entry| entry.map(|directory_entry| directory_entry.file_name()))
                .collect::<io::Result<Vec<_>>>()?;
            assert_eq!(owned_entries, [OsString::from("donor")]);
            assert!(fs::symlink_metadata(owned)?.is_dir());
            assert_eq!(fs::canonicalize(owned)?, owned);
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no worker entry")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(
                fs::symlink_metadata(fixture.worker.join("CACHEDIR.TAG"))
                    .expect_err("no published worker tag")
                    .kind(),
                ErrorKind::NotFound
            );

            Ok(())
        }

        #[test]
        #[expect(
            clippy::panic_in_result_fn,
            reason = "direct seed assertions follow fallible filesystem arrangement"
        )]
        fn refuses_floating_zero_in_the_unsigned_fingerprint_field() -> io::Result<()> {
            let fixture = admission_fixture(0);
            let source = fixture.source.path();
            let owned = fixture.owned.path();
            let control = fixture.control.join("lib-dependency.json");
            let expected_control = br#"{"deps":[[0,"",false,0.0]]}"#;
            let expected_tag = b"Signature: 8a477f597d28d172789f06886806bc55\n";
            fs::write(&control, expected_control)?;
            fs::write(fixture.donor.join("CACHEDIR.TAG"), expected_tag)?;
            let expected_depinfo = fs::read(&fixture.depinfo)?;
            let expected_identity = fs::read(fixture.control.join("lib-dependency"))?;
            let paths = [
                "debug/deps/dependency-0000000000000000.d",
                "debug/deps/libdependency-0000000000000000.rlib",
                "debug/.fingerprint/dependency-0000000000000000/lib-dependency.json",
                "debug/.fingerprint/dependency-0000000000000000/lib-dependency",
                "CACHEDIR.TAG",
            ];
            let expected_bytes = [
                expected_depinfo,
                b"dependency".to_vec(),
                expected_control.to_vec(),
                expected_identity,
                expected_tag.to_vec(),
            ];
            let directories = [
                ("", 2),
                ("debug", 2),
                ("debug/deps", 2),
                ("debug/.fingerprint", 1),
                ("debug/.fingerprint/dependency-0000000000000000", 2),
            ];
            let immutable = [source.to_path_buf()];

            let result = seed(&fixture.donor, &fixture.worker, owned, &immutable);

            let error = result.expect_err("the malformed dependency tuple refuses publication");
            assert_eq!(
                (error.kind(), error.to_string()),
                (
                    ErrorKind::InvalidData,
                    String::from("unknown Cargo dependency shape")
                ),
            );
            let observed = paths
                .iter()
                .map(|relative| {
                    let path = fixture.donor.join(relative);
                    Ok((fs::read(&path)?, fs::symlink_metadata(path)?.is_file()))
                })
                .collect::<io::Result<Vec<_>>>()?;
            let expected = expected_bytes
                .into_iter()
                .map(|bytes| (bytes, true))
                .collect::<Vec<_>>();
            assert_eq!(observed, expected);
            let tree = directories
                .iter()
                .map(|&(relative, _)| {
                    let path = fixture.donor.join(relative);
                    Ok((
                        fs::symlink_metadata(&path)?.is_dir(),
                        fs::read_dir(path)?.collect::<io::Result<Vec<_>>>()?.len(),
                    ))
                })
                .collect::<io::Result<Vec<_>>>()?;
            assert_eq!(tree, directories.map(|(_, count)| (true, count)));
            assert_eq!(fs::canonicalize(&fixture.donor)?, fixture.donor);
            let source_file = source.join("lib.rs");
            assert_eq!(
                (
                    fs::read(&source_file)?,
                    fs::symlink_metadata(source_file)?.is_file()
                ),
                (b"pub fn value() -> u8 { 7 }".to_vec(), true),
            );
            assert!(fs::symlink_metadata(source)?.is_dir());
            assert_eq!(fs::canonicalize(source)?, source);
            let source_entries = fs::read_dir(source)?
                .map(|entry| entry.map(|directory_entry| directory_entry.file_name()))
                .collect::<io::Result<Vec<_>>>()?;
            assert_eq!(source_entries, [OsString::from("lib.rs")]);
            let owned_entries = fs::read_dir(owned)?
                .map(|entry| entry.map(|directory_entry| directory_entry.file_name()))
                .collect::<io::Result<Vec<_>>>()?;
            assert_eq!(owned_entries, [OsString::from("donor")]);
            assert!(fs::symlink_metadata(owned)?.is_dir());
            assert_eq!(fs::canonicalize(owned)?, owned);
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no worker entry")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(
                fs::symlink_metadata(fixture.worker.join("CACHEDIR.TAG"))
                    .expect_err("no published worker tag")
                    .kind(),
                ErrorKind::NotFound
            );

            Ok(())
        }

        #[test]
        #[expect(
            clippy::panic_in_result_fn,
            reason = "direct seed assertions follow fallible filesystem arrangement"
        )]
        fn refuses_a_negative_integer_in_the_unsigned_package_field() -> io::Result<()> {
            let fixture = admission_fixture(0);
            let source = fixture.source.path();
            let owned = fixture.owned.path();
            let control = fixture.control.join("lib-dependency.json");
            let expected_control = br#"{"deps":[[-1,"",false,0]]}"#;
            let expected_tag = b"Signature: 8a477f597d28d172789f06886806bc55\n";
            fs::write(&control, expected_control)?;
            fs::write(fixture.donor.join("CACHEDIR.TAG"), expected_tag)?;
            let expected_depinfo = fs::read(&fixture.depinfo)?;
            let expected_identity = fs::read(fixture.control.join("lib-dependency"))?;
            let paths = [
                "debug/deps/dependency-0000000000000000.d",
                "debug/deps/libdependency-0000000000000000.rlib",
                "debug/.fingerprint/dependency-0000000000000000/lib-dependency.json",
                "debug/.fingerprint/dependency-0000000000000000/lib-dependency",
                "CACHEDIR.TAG",
            ];
            let expected_bytes = [
                expected_depinfo,
                b"dependency".to_vec(),
                expected_control.to_vec(),
                expected_identity,
                expected_tag.to_vec(),
            ];
            let directories = [
                ("", 2),
                ("debug", 2),
                ("debug/deps", 2),
                ("debug/.fingerprint", 1),
                ("debug/.fingerprint/dependency-0000000000000000", 2),
            ];
            let immutable = [source.to_path_buf()];

            let result = seed(&fixture.donor, &fixture.worker, owned, &immutable);

            let error = result.expect_err("the malformed dependency tuple refuses publication");
            assert_eq!(
                (error.kind(), error.to_string()),
                (
                    ErrorKind::InvalidData,
                    String::from("unknown Cargo dependency shape")
                ),
            );
            let observed = paths
                .iter()
                .map(|relative| {
                    let path = fixture.donor.join(relative);
                    Ok((fs::read(&path)?, fs::symlink_metadata(path)?.is_file()))
                })
                .collect::<io::Result<Vec<_>>>()?;
            let expected = expected_bytes
                .into_iter()
                .map(|bytes| (bytes, true))
                .collect::<Vec<_>>();
            assert_eq!(observed, expected);
            let tree = directories
                .iter()
                .map(|&(relative, _)| {
                    let path = fixture.donor.join(relative);
                    Ok((
                        fs::symlink_metadata(&path)?.is_dir(),
                        fs::read_dir(path)?.collect::<io::Result<Vec<_>>>()?.len(),
                    ))
                })
                .collect::<io::Result<Vec<_>>>()?;
            assert_eq!(tree, directories.map(|(_, count)| (true, count)));
            assert_eq!(fs::canonicalize(&fixture.donor)?, fixture.donor);
            let source_file = source.join("lib.rs");
            assert_eq!(
                (
                    fs::read(&source_file)?,
                    fs::symlink_metadata(source_file)?.is_file()
                ),
                (b"pub fn value() -> u8 { 7 }".to_vec(), true),
            );
            assert!(fs::symlink_metadata(source)?.is_dir());
            assert_eq!(fs::canonicalize(source)?, source);
            let source_entries = fs::read_dir(source)?
                .map(|entry| entry.map(|directory_entry| directory_entry.file_name()))
                .collect::<io::Result<Vec<_>>>()?;
            assert_eq!(source_entries, [OsString::from("lib.rs")]);
            let owned_entries = fs::read_dir(owned)?
                .map(|entry| entry.map(|directory_entry| directory_entry.file_name()))
                .collect::<io::Result<Vec<_>>>()?;
            assert_eq!(owned_entries, [OsString::from("donor")]);
            assert!(fs::symlink_metadata(owned)?.is_dir());
            assert_eq!(fs::canonicalize(owned)?, owned);
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no worker entry")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(
                fs::symlink_metadata(fixture.worker.join("CACHEDIR.TAG"))
                    .expect_err("no published worker tag")
                    .kind(),
                ErrorKind::NotFound
            );

            Ok(())
        }

        #[test]
        #[expect(
            clippy::panic_in_result_fn,
            reason = "direct seed assertions follow fallible filesystem arrangement"
        )]
        fn refuses_a_negative_integer_in_the_unsigned_fingerprint_field() -> io::Result<()> {
            let fixture = admission_fixture(0);
            let source = fixture.source.path();
            let owned = fixture.owned.path();
            let control = fixture.control.join("lib-dependency.json");
            let expected_control = br#"{"deps":[[0,"",false,-1]]}"#;
            let expected_tag = b"Signature: 8a477f597d28d172789f06886806bc55\n";
            fs::write(&control, expected_control)?;
            fs::write(fixture.donor.join("CACHEDIR.TAG"), expected_tag)?;
            let expected_depinfo = fs::read(&fixture.depinfo)?;
            let expected_identity = fs::read(fixture.control.join("lib-dependency"))?;
            let paths = [
                "debug/deps/dependency-0000000000000000.d",
                "debug/deps/libdependency-0000000000000000.rlib",
                "debug/.fingerprint/dependency-0000000000000000/lib-dependency.json",
                "debug/.fingerprint/dependency-0000000000000000/lib-dependency",
                "CACHEDIR.TAG",
            ];
            let expected_bytes = [
                expected_depinfo,
                b"dependency".to_vec(),
                expected_control.to_vec(),
                expected_identity,
                expected_tag.to_vec(),
            ];
            let directories = [
                ("", 2),
                ("debug", 2),
                ("debug/deps", 2),
                ("debug/.fingerprint", 1),
                ("debug/.fingerprint/dependency-0000000000000000", 2),
            ];
            let immutable = [source.to_path_buf()];

            let result = seed(&fixture.donor, &fixture.worker, owned, &immutable);

            let error = result.expect_err("the malformed dependency tuple refuses publication");
            assert_eq!(
                (error.kind(), error.to_string()),
                (
                    ErrorKind::InvalidData,
                    String::from("unknown Cargo dependency shape")
                ),
            );
            let observed = paths
                .iter()
                .map(|relative| {
                    let path = fixture.donor.join(relative);
                    Ok((fs::read(&path)?, fs::symlink_metadata(path)?.is_file()))
                })
                .collect::<io::Result<Vec<_>>>()?;
            let expected = expected_bytes
                .into_iter()
                .map(|bytes| (bytes, true))
                .collect::<Vec<_>>();
            assert_eq!(observed, expected);
            let tree = directories
                .iter()
                .map(|&(relative, _)| {
                    let path = fixture.donor.join(relative);
                    Ok((
                        fs::symlink_metadata(&path)?.is_dir(),
                        fs::read_dir(path)?.collect::<io::Result<Vec<_>>>()?.len(),
                    ))
                })
                .collect::<io::Result<Vec<_>>>()?;
            assert_eq!(tree, directories.map(|(_, count)| (true, count)));
            assert_eq!(fs::canonicalize(&fixture.donor)?, fixture.donor);
            let source_file = source.join("lib.rs");
            assert_eq!(
                (
                    fs::read(&source_file)?,
                    fs::symlink_metadata(source_file)?.is_file()
                ),
                (b"pub fn value() -> u8 { 7 }".to_vec(), true),
            );
            assert!(fs::symlink_metadata(source)?.is_dir());
            assert_eq!(fs::canonicalize(source)?, source);
            let source_entries = fs::read_dir(source)?
                .map(|entry| entry.map(|directory_entry| directory_entry.file_name()))
                .collect::<io::Result<Vec<_>>>()?;
            assert_eq!(source_entries, [OsString::from("lib.rs")]);
            let owned_entries = fs::read_dir(owned)?
                .map(|entry| entry.map(|directory_entry| directory_entry.file_name()))
                .collect::<io::Result<Vec<_>>>()?;
            assert_eq!(owned_entries, [OsString::from("donor")]);
            assert!(fs::symlink_metadata(owned)?.is_dir());
            assert_eq!(fs::canonicalize(owned)?, owned);
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no worker entry")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(
                fs::symlink_metadata(fixture.worker.join("CACHEDIR.TAG"))
                    .expect_err("no published worker tag")
                    .kind(),
                ErrorKind::NotFound
            );

            Ok(())
        }

        #[test]
        #[expect(
            clippy::panic_in_result_fn,
            reason = "direct seed assertions follow fallible filesystem arrangement"
        )]
        fn refuses_a_five_element_array_in_the_fingerprint_field() -> io::Result<()> {
            let fixture = admission_fixture(0);
            let source = fixture.source.path();
            let owned = fixture.owned.path();
            let control = fixture.control.join("lib-dependency.json");
            let expected_control = br#"{"deps":[[0,"",false,[0,0,0,0,0]]]}"#;
            let expected_tag = b"Signature: 8a477f597d28d172789f06886806bc55\n";
            fs::write(&control, expected_control)?;
            fs::write(fixture.donor.join("CACHEDIR.TAG"), expected_tag)?;
            let expected_depinfo = fs::read(&fixture.depinfo)?;
            let expected_identity = fs::read(fixture.control.join("lib-dependency"))?;
            let paths = [
                "debug/deps/dependency-0000000000000000.d",
                "debug/deps/libdependency-0000000000000000.rlib",
                "debug/.fingerprint/dependency-0000000000000000/lib-dependency.json",
                "debug/.fingerprint/dependency-0000000000000000/lib-dependency",
                "CACHEDIR.TAG",
            ];
            let expected_bytes = [
                expected_depinfo,
                b"dependency".to_vec(),
                expected_control.to_vec(),
                expected_identity,
                expected_tag.to_vec(),
            ];
            let directories = [
                ("", 2),
                ("debug", 2),
                ("debug/deps", 2),
                ("debug/.fingerprint", 1),
                ("debug/.fingerprint/dependency-0000000000000000", 2),
            ];
            let immutable = [source.to_path_buf()];

            let result = seed(&fixture.donor, &fixture.worker, owned, &immutable);

            let error = result.expect_err("the malformed dependency tuple refuses publication");
            assert_eq!(
                (error.kind(), error.to_string()),
                (
                    ErrorKind::InvalidData,
                    String::from("unknown Cargo dependency shape")
                ),
            );
            let observed = paths
                .iter()
                .map(|relative| {
                    let path = fixture.donor.join(relative);
                    Ok((fs::read(&path)?, fs::symlink_metadata(path)?.is_file()))
                })
                .collect::<io::Result<Vec<_>>>()?;
            let expected = expected_bytes
                .into_iter()
                .map(|bytes| (bytes, true))
                .collect::<Vec<_>>();
            assert_eq!(observed, expected);
            let tree = directories
                .iter()
                .map(|&(relative, _)| {
                    let path = fixture.donor.join(relative);
                    Ok((
                        fs::symlink_metadata(&path)?.is_dir(),
                        fs::read_dir(path)?.collect::<io::Result<Vec<_>>>()?.len(),
                    ))
                })
                .collect::<io::Result<Vec<_>>>()?;
            assert_eq!(tree, directories.map(|(_, count)| (true, count)));
            assert_eq!(fs::canonicalize(&fixture.donor)?, fixture.donor);
            let source_file = source.join("lib.rs");
            assert_eq!(
                (
                    fs::read(&source_file)?,
                    fs::symlink_metadata(source_file)?.is_file()
                ),
                (b"pub fn value() -> u8 { 7 }".to_vec(), true),
            );
            assert!(fs::symlink_metadata(source)?.is_dir());
            assert_eq!(fs::canonicalize(source)?, source);
            let source_entries = fs::read_dir(source)?
                .map(|entry| entry.map(|directory_entry| directory_entry.file_name()))
                .collect::<io::Result<Vec<_>>>()?;
            assert_eq!(source_entries, [OsString::from("lib.rs")]);
            let owned_entries = fs::read_dir(owned)?
                .map(|entry| entry.map(|directory_entry| directory_entry.file_name()))
                .collect::<io::Result<Vec<_>>>()?;
            assert_eq!(owned_entries, [OsString::from("donor")]);
            assert!(fs::symlink_metadata(owned)?.is_dir());
            assert_eq!(fs::canonicalize(owned)?, owned);
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no worker entry")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(
                fs::symlink_metadata(fixture.worker.join("CACHEDIR.TAG"))
                    .expect_err("no published worker tag")
                    .kind(),
                ErrorKind::NotFound
            );

            Ok(())
        }

        #[test]
        #[expect(
            clippy::panic_in_result_fn,
            reason = "direct seed assertions follow fallible filesystem arrangement"
        )]
        fn refuses_a_nonarray_dependency_before_a_valid_tuple() -> io::Result<()> {
            let fixture = admission_fixture(0);
            let source = fixture.source.path();
            let owned = fixture.owned.path();
            let control = fixture.control.join("lib-dependency.json");
            let expected_control = br#"{"deps":[0,[0,"",false,0]]}"#;
            let expected_tag = b"Signature: 8a477f597d28d172789f06886806bc55\n";
            fs::write(&control, expected_control)?;
            fs::write(fixture.donor.join("CACHEDIR.TAG"), expected_tag)?;
            let expected_depinfo = fs::read(&fixture.depinfo)?;
            let expected_identity = fs::read(fixture.control.join("lib-dependency"))?;
            let paths = [
                "debug/deps/dependency-0000000000000000.d",
                "debug/deps/libdependency-0000000000000000.rlib",
                "debug/.fingerprint/dependency-0000000000000000/lib-dependency.json",
                "debug/.fingerprint/dependency-0000000000000000/lib-dependency",
                "CACHEDIR.TAG",
            ];
            let expected_bytes = [
                expected_depinfo,
                b"dependency".to_vec(),
                expected_control.to_vec(),
                expected_identity,
                expected_tag.to_vec(),
            ];
            let directories = [
                ("", 2),
                ("debug", 2),
                ("debug/deps", 2),
                ("debug/.fingerprint", 1),
                ("debug/.fingerprint/dependency-0000000000000000", 2),
            ];
            let immutable = [source.to_path_buf()];

            let result = seed(&fixture.donor, &fixture.worker, owned, &immutable);

            let error = result.expect_err("the malformed dependency tuple refuses publication");
            assert_eq!(
                (error.kind(), error.to_string()),
                (
                    ErrorKind::InvalidData,
                    String::from("malformed Cargo dependency")
                ),
            );
            let observed = paths
                .iter()
                .map(|relative| {
                    let path = fixture.donor.join(relative);
                    Ok((fs::read(&path)?, fs::symlink_metadata(path)?.is_file()))
                })
                .collect::<io::Result<Vec<_>>>()?;
            let expected = expected_bytes
                .into_iter()
                .map(|bytes| (bytes, true))
                .collect::<Vec<_>>();
            assert_eq!(observed, expected);
            let tree = directories
                .iter()
                .map(|&(relative, _)| {
                    let path = fixture.donor.join(relative);
                    Ok((
                        fs::symlink_metadata(&path)?.is_dir(),
                        fs::read_dir(path)?.collect::<io::Result<Vec<_>>>()?.len(),
                    ))
                })
                .collect::<io::Result<Vec<_>>>()?;
            assert_eq!(tree, directories.map(|(_, count)| (true, count)));
            assert_eq!(fs::canonicalize(&fixture.donor)?, fixture.donor);
            let source_file = source.join("lib.rs");
            assert_eq!(
                (
                    fs::read(&source_file)?,
                    fs::symlink_metadata(source_file)?.is_file()
                ),
                (b"pub fn value() -> u8 { 7 }".to_vec(), true),
            );
            assert!(fs::symlink_metadata(source)?.is_dir());
            assert_eq!(fs::canonicalize(source)?, source);
            let source_entries = fs::read_dir(source)?
                .map(|entry| entry.map(|directory_entry| directory_entry.file_name()))
                .collect::<io::Result<Vec<_>>>()?;
            assert_eq!(source_entries, [OsString::from("lib.rs")]);
            let owned_entries = fs::read_dir(owned)?
                .map(|entry| entry.map(|directory_entry| directory_entry.file_name()))
                .collect::<io::Result<Vec<_>>>()?;
            assert_eq!(owned_entries, [OsString::from("donor")]);
            assert!(fs::symlink_metadata(owned)?.is_dir());
            assert_eq!(fs::canonicalize(owned)?, owned);
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no worker entry")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(
                fs::symlink_metadata(fixture.worker.join("CACHEDIR.TAG"))
                    .expect_err("no published worker tag")
                    .kind(),
                ErrorKind::NotFound
            );

            Ok(())
        }

        #[test]
        #[expect(
            clippy::panic_in_result_fn,
            reason = "direct seed assertions follow fallible filesystem arrangement"
        )]
        fn refuses_a_nonarray_dependency_after_a_valid_tuple() -> io::Result<()> {
            let fixture = admission_fixture(0);
            let source = fixture.source.path();
            let owned = fixture.owned.path();
            let control = fixture.control.join("lib-dependency.json");
            let expected_control = br#"{"deps":[[0,"",false,0],0]}"#;
            let expected_tag = b"Signature: 8a477f597d28d172789f06886806bc55\n";
            fs::write(&control, expected_control)?;
            fs::write(fixture.donor.join("CACHEDIR.TAG"), expected_tag)?;
            let expected_depinfo = fs::read(&fixture.depinfo)?;
            let expected_identity = fs::read(fixture.control.join("lib-dependency"))?;
            let paths = [
                "debug/deps/dependency-0000000000000000.d",
                "debug/deps/libdependency-0000000000000000.rlib",
                "debug/.fingerprint/dependency-0000000000000000/lib-dependency.json",
                "debug/.fingerprint/dependency-0000000000000000/lib-dependency",
                "CACHEDIR.TAG",
            ];
            let expected_bytes = [
                expected_depinfo,
                b"dependency".to_vec(),
                expected_control.to_vec(),
                expected_identity,
                expected_tag.to_vec(),
            ];
            let directories = [
                ("", 2),
                ("debug", 2),
                ("debug/deps", 2),
                ("debug/.fingerprint", 1),
                ("debug/.fingerprint/dependency-0000000000000000", 2),
            ];
            let immutable = [source.to_path_buf()];

            let result = seed(&fixture.donor, &fixture.worker, owned, &immutable);

            let error = result.expect_err("the malformed dependency tuple refuses publication");
            assert_eq!(
                (error.kind(), error.to_string()),
                (
                    ErrorKind::InvalidData,
                    String::from("malformed Cargo dependency")
                ),
            );
            let observed = paths
                .iter()
                .map(|relative| {
                    let path = fixture.donor.join(relative);
                    Ok((fs::read(&path)?, fs::symlink_metadata(path)?.is_file()))
                })
                .collect::<io::Result<Vec<_>>>()?;
            let expected = expected_bytes
                .into_iter()
                .map(|bytes| (bytes, true))
                .collect::<Vec<_>>();
            assert_eq!(observed, expected);
            let tree = directories
                .iter()
                .map(|&(relative, _)| {
                    let path = fixture.donor.join(relative);
                    Ok((
                        fs::symlink_metadata(&path)?.is_dir(),
                        fs::read_dir(path)?.collect::<io::Result<Vec<_>>>()?.len(),
                    ))
                })
                .collect::<io::Result<Vec<_>>>()?;
            assert_eq!(tree, directories.map(|(_, count)| (true, count)));
            assert_eq!(fs::canonicalize(&fixture.donor)?, fixture.donor);
            let source_file = source.join("lib.rs");
            assert_eq!(
                (
                    fs::read(&source_file)?,
                    fs::symlink_metadata(source_file)?.is_file()
                ),
                (b"pub fn value() -> u8 { 7 }".to_vec(), true),
            );
            assert!(fs::symlink_metadata(source)?.is_dir());
            assert_eq!(fs::canonicalize(source)?, source);
            let source_entries = fs::read_dir(source)?
                .map(|entry| entry.map(|directory_entry| directory_entry.file_name()))
                .collect::<io::Result<Vec<_>>>()?;
            assert_eq!(source_entries, [OsString::from("lib.rs")]);
            let owned_entries = fs::read_dir(owned)?
                .map(|entry| entry.map(|directory_entry| directory_entry.file_name()))
                .collect::<io::Result<Vec<_>>>()?;
            assert_eq!(owned_entries, [OsString::from("donor")]);
            assert!(fs::symlink_metadata(owned)?.is_dir());
            assert_eq!(fs::canonicalize(owned)?, owned);
            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no worker entry")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(
                fs::symlink_metadata(fixture.worker.join("CACHEDIR.TAG"))
                    .expect_err("no published worker tag")
                    .kind(),
                ErrorKind::NotFound
            );

            Ok(())
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn admits_logical_ancestor_alias_fixture() -> AliasFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let alias = root.join("alias");
            symlink(&root, &alias).expect("ancestor alias");
            let donor = alias.join("donor");
            let workspace = alias.join("workspace");
            let workers = alias.join("workers");
            fs::create_dir_all(&workspace).expect("workspace");
            fs::create_dir_all(&workers).expect("private workers");
            let origin = fixture_unit(&donor, "origin", "cccccccccccccccc", &[], false);
            {}
            let destination = { workers.join("target") };
            let allowed = { vec![origin.path().to_path_buf()] };

            AliasFixture {
                _temporary: temporary,
                _root: root,
                _alias: alias,
                donor,
                workspace,
                _workers: workers,
                _origin: origin,
                destination,
                allowed,
            }
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn refuses_canonical_donor_overlap_fixture() -> AliasFixture
        {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let alias = root.join("alias");
            symlink(&root, &alias).expect("ancestor alias");
            let donor = alias.join("donor");
            let workspace = alias.join("workspace");
            let workers = alias.join("workers");
            fs::create_dir_all(&workspace).expect("workspace");
            fs::create_dir_all(&workers).expect("private workers");
            let origin = fixture_unit(&donor, "origin", "cccccccccccccccc", &[], false);
            {}
            let destination = { donor.join("child") };
            let allowed = { vec![origin.path().to_path_buf()] };

            AliasFixture {
                _temporary: temporary,
                _root: root,
                _alias: alias,
                donor,
                workspace,
                _workers: workers,
                _origin: origin,
                destination,
                allowed,
            }
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn refuses_allowlisted_workspace_source_fixture()
        -> AliasFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let alias = root.join("alias");
            symlink(&root, &alias).expect("ancestor alias");
            let donor = alias.join("donor");
            let workspace = alias.join("workspace");
            let workers = alias.join("workers");
            fs::create_dir_all(&workspace).expect("workspace");
            fs::create_dir_all(&workers).expect("private workers");
            let origin = fixture_unit(&donor, "origin", "cccccccccccccccc", &[], false);
            {}
            let destination = { workers.join("target") };
            let allowed = {
                let mutable = fs::canonicalize(&workspace)
                    .expect("canonical workspace")
                    .join("lib.rs");
                fs::write(&mutable, b"pub fn value() -> u8 { 9 }").expect("mutable source");
                let depinfo = donor.join("debug/deps/origin-cccccccccccccccc.d");
                let document = fs::read_to_string(&depinfo).expect("depinfo");
                fs::write(
                    &depinfo,
                    document.replace(
                        &origin.path().join("lib.rs").display().to_string(),
                        &mutable.display().to_string(),
                    ),
                )
                .expect("mutable source depinfo");
                vec![fs::canonicalize(&workspace).expect("mutable source root")]
            };

            AliasFixture {
                _temporary: temporary,
                _root: root,
                _alias: alias,
                donor,
                workspace,
                _workers: workers,
                _origin: origin,
                destination,
                allowed,
            }
        }

        #[cfg(unix)]
        pub(in crate::dependency_seed) fn admits_canonical_producer_spelling_fixture()
        -> AliasFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let alias = root.join("alias");
            symlink(&root, &alias).expect("ancestor alias");
            let donor = alias.join("donor");
            let workspace = alias.join("workspace");
            let workers = alias.join("workers");
            fs::create_dir_all(&workspace).expect("workspace");
            fs::create_dir_all(&workers).expect("private workers");
            let origin = fixture_unit(&donor, "origin", "cccccccccccccccc", &[], false);

            let depinfo = donor.join("debug/deps/origin-cccccccccccccccc.d");
            let document = fs::read_to_string(&depinfo).expect("depinfo");
            fs::write(
                &depinfo,
                document.replace(
                    &donor.display().to_string(),
                    &fs::canonicalize(&donor)
                        .expect("canonical donor")
                        .display()
                        .to_string(),
                ),
            )
            .expect("canonical producers");
            let destination = { workers.join("target") };
            let allowed = { vec![origin.path().to_path_buf()] };

            AliasFixture {
                _temporary: temporary,
                _root: root,
                _alias: alias,
                donor,
                workspace,
                _workers: workers,
                _origin: origin,
                destination,
                allowed,
            }
        }

        #[cfg(unix)]
        #[test]
        fn admits_logical_ancestor_alias() {
            let fixture = admits_logical_ancestor_alias_fixture();
            let donor = fixture.donor.clone();
            let workspace = fixture.workspace.clone();
            let destination = fixture.destination.clone();
            let allowed = fixture.allowed;

            let result = seed(&donor, &destination, &workspace, &allowed);
            let library = "debug/deps/liborigin-cccccccccccccccc.rlib";

            result.expect("safe alias roots");
            assert_eq!(
                fs::read(destination.join("CACHEDIR.TAG")).expect("published target tag"),
                b"Signature: 8a477f597d28d172789f06886806bc55\n"
            );
            assert_eq!(
                fs::read(destination.join(library)).expect("private library"),
                b"dependency"
            );
            fs::write(destination.join(library), b"private").expect("private write");
            assert_eq!(
                fs::read(donor.join(library)).expect("unchanged donor"),
                b"dependency"
            );
        }

        #[cfg(unix)]
        #[test]
        fn refuses_canonical_donor_overlap() {
            let fixture = refuses_canonical_donor_overlap_fixture();
            let donor = fixture.donor.clone();
            let workspace = fixture.workspace.clone();
            let destination = fixture.destination.clone();
            let allowed = fixture.allowed;

            let result = seed(&donor, &destination, &workspace, &allowed);
            let library = "debug/deps/liborigin-cccccccccccccccc.rlib";

            result.expect_err("foreign input is refused");
            assert_eq!(
                fs::symlink_metadata(destination)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(
                fs::read(donor.join(library)).expect("unchanged donor"),
                b"dependency"
            );
        }

        #[cfg(unix)]
        #[test]
        fn refuses_allowlisted_workspace_source() {
            let fixture = refuses_allowlisted_workspace_source_fixture();
            let donor = fixture.donor.clone();
            let workspace = fixture.workspace.clone();
            let destination = fixture.destination.clone();
            let allowed = fixture.allowed;

            let result = seed(&donor, &destination, &workspace, &allowed);
            let library = "debug/deps/liborigin-cccccccccccccccc.rlib";

            result.expect_err("foreign input is refused");
            assert_eq!(
                fs::symlink_metadata(destination)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(
                fs::read(donor.join(library)).expect("unchanged donor"),
                b"dependency"
            );
        }

        #[cfg(unix)]
        #[test]
        fn admits_canonical_producer_spelling() {
            let fixture = admits_canonical_producer_spelling_fixture();
            let donor = fixture.donor.clone();
            let workspace = fixture.workspace.clone();
            let destination = fixture.destination.clone();
            let allowed = fixture.allowed;

            let result = seed(&donor, &destination, &workspace, &allowed);
            let library = "debug/deps/liborigin-cccccccccccccccc.rlib";

            result.expect("safe alias roots");
            assert_eq!(
                fs::read(destination.join("CACHEDIR.TAG")).expect("published target tag"),
                b"Signature: 8a477f597d28d172789f06886806bc55\n"
            );
            assert_eq!(
                fs::read(destination.join(library)).expect("private library"),
                b"dependency"
            );
            fs::write(destination.join(library), b"private").expect("private write");
            assert_eq!(
                fs::read(donor.join(library)).expect("unchanged donor"),
                b"dependency"
            );
        }

        pub(in crate::dependency_seed) fn copies_stable_environment_records_fixture()
        -> EnvironmentFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            #[cfg(unix)]
            let donor = {
                use std::os::unix::fs::symlink;
                let alias = root.join("alias");
                symlink(&root, &alias).expect("ancestor alias");
                alias.join("donor")
            };
            #[cfg(not(unix))]
            let donor = root.join("donor");
            let destination = root.join("destination");
            let origin = fixture_unit(&donor, "origin", "cccccccccccccccc", &[], false);
            let depinfo = donor.join("debug/deps/origin-cccccccccccccccc.d");
            let mut document = fs::read_to_string(&depinfo).expect("depinfo");
            document.push_str("# stable Cargo control comment\n# env-dep:ABSENT\n");
            document.push_str("# env-dep:VALUE=");
            document.push_str(&{ "stable".to_owned() });
            document.push('\n');
            fs::write(&depinfo, &document).expect("environment controls");

            EnvironmentFixture {
                _temporary: temporary,
                root,
                donor,
                destination,
                origin,
                depinfo,
                document,
            }
        }

        pub(in crate::dependency_seed) fn refuses_logical_donor_environment_fixture()
        -> EnvironmentFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            #[cfg(unix)]
            let donor = {
                use std::os::unix::fs::symlink;
                let alias = root.join("alias");
                symlink(&root, &alias).expect("ancestor alias");
                alias.join("donor")
            };
            #[cfg(not(unix))]
            let donor = root.join("donor");
            let destination = root.join("destination");
            let origin = fixture_unit(&donor, "origin", "cccccccccccccccc", &[], false);
            let depinfo = donor.join("debug/deps/origin-cccccccccccccccc.d");
            let mut document = fs::read_to_string(&depinfo).expect("depinfo");
            document.push_str("# stable Cargo control comment\n# env-dep:ABSENT\n");
            document.push_str("# env-dep:VALUE=");
            document.push_str(&{ donor.display().to_string() });
            document.push('\n');
            fs::write(&depinfo, &document).expect("environment controls");

            EnvironmentFixture {
                _temporary: temporary,
                root,
                donor,
                destination,
                origin,
                depinfo,
                document,
            }
        }

        pub(in crate::dependency_seed) fn refuses_canonical_donor_environment_fixture()
        -> EnvironmentFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            #[cfg(unix)]
            let donor = {
                use std::os::unix::fs::symlink;
                let alias = root.join("alias");
                symlink(&root, &alias).expect("ancestor alias");
                alias.join("donor")
            };
            #[cfg(not(unix))]
            let donor = root.join("donor");
            let destination = root.join("destination");
            let origin = fixture_unit(&donor, "origin", "cccccccccccccccc", &[], false);
            let depinfo = donor.join("debug/deps/origin-cccccccccccccccc.d");
            let mut document = fs::read_to_string(&depinfo).expect("depinfo");
            document.push_str("# stable Cargo control comment\n# env-dep:ABSENT\n");
            document.push_str("# env-dep:VALUE=");
            document.push_str(&{
                fs::canonicalize(&donor)
                    .expect("canonical donor")
                    .display()
                    .to_string()
            });
            document.push('\n');
            fs::write(&depinfo, &document).expect("environment controls");

            EnvironmentFixture {
                _temporary: temporary,
                root,
                donor,
                destination,
                origin,
                depinfo,
                document,
            }
        }

        #[test]
        fn copies_stable_environment_records() {
            let fixture = copies_stable_environment_records_fixture();
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let destination = fixture.destination.clone();
            let origin = &fixture.origin;
            let depinfo = fixture.depinfo.clone();
            let document = fixture.document.clone();

            let result = seed(&donor, &destination, &root, &[origin.path().to_path_buf()]);
            let library = "debug/deps/liborigin-cccccccccccccccc.rlib";

            result.expect("relocatable environment controls");
            assert_eq!(
                fs::read(destination.join("CACHEDIR.TAG")).expect("published target tag"),
                b"Signature: 8a477f597d28d172789f06886806bc55\n"
            );
            assert_eq!(
                fs::read(destination.join(library)).expect("retained library"),
                b"dependency"
            );
            assert_eq!(
                fs::read_to_string(destination.join("debug/deps/origin-cccccccccccccccc.d"))
                    .expect("copied exact controls"),
                document
            );
            assert_eq!(
                fs::read_to_string(&depinfo).expect("unchanged donor controls"),
                document
            );
            assert_eq!(
                fs::read(donor.join(library)).expect("unchanged donor"),
                b"dependency"
            );
        }

        #[test]
        fn refuses_logical_donor_environment() {
            let fixture = refuses_logical_donor_environment_fixture();
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let destination = fixture.destination.clone();
            let origin = &fixture.origin;
            let depinfo = fixture.depinfo.clone();
            let document = fixture.document.clone();

            let result = seed(&donor, &destination, &root, &[origin.path().to_path_buf()]);
            let library = "debug/deps/liborigin-cccccccccccccccc.rlib";

            result.expect_err("foreign input is refused");
            assert_eq!(
                fs::symlink_metadata(destination)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(
                fs::read_to_string(&depinfo).expect("unchanged donor controls"),
                document
            );
            assert_eq!(
                fs::read(donor.join(library)).expect("unchanged donor"),
                b"dependency"
            );
        }

        #[test]
        fn refuses_canonical_donor_environment() {
            let fixture = refuses_canonical_donor_environment_fixture();
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let destination = fixture.destination.clone();
            let origin = &fixture.origin;
            let depinfo = fixture.depinfo.clone();
            let document = fixture.document.clone();

            let result = seed(&donor, &destination, &root, &[origin.path().to_path_buf()]);
            let library = "debug/deps/liborigin-cccccccccccccccc.rlib";

            result.expect_err("foreign input is refused");
            assert_eq!(
                fs::symlink_metadata(destination)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(
                fs::read_to_string(&depinfo).expect("unchanged donor controls"),
                document
            );
            assert_eq!(
                fs::read(donor.join(library)).expect("unchanged donor"),
                b"dependency"
            );
        }

        pub(in crate::dependency_seed) fn admits_immutable_identity_aliases_fixture() -> GraphFixture
        {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let destination = root.join("destination");
            let origin = fixture_unit(&donor, "origin", "cccccccccccccccc", &[], false);
            let consumer = fixture_unit(&donor, "consumer", "aaaaaaaaaaaaaaaa", &["origin"], false);
            let fingerprint = donor.join("debug/.fingerprint/consumer-aaaaaaaaaaaaaaaa");
            {
                fs::copy(
                    donor.join("debug/.fingerprint/origin-cccccccccccccccc/lib-origin"),
                    fingerprint.join("lib-consumer"),
                )
                .map(|_bytes| ())
            }
            .expect("invalid control fixture");
            {}
            {}
            {}
            let expected = fs::read(fingerprint.join("lib-consumer")).expect("donor identity");

            GraphFixture {
                _temporary: temporary,
                root,
                donor,
                destination,
                origin,
                consumer,
                fingerprint,
                expected,
            }
        }

        #[test]
        fn admits_immutable_identity_aliases() {
            let fixture = admits_immutable_identity_aliases_fixture();
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let destination = fixture.destination.clone();
            let origin = &fixture.origin;
            let consumer = &fixture.consumer;
            let fingerprint = fixture.fingerprint.clone();
            let expected = fixture.expected.clone();

            let result = seed(&donor, &destination, &root, &{
                vec![origin.path().to_path_buf(), consumer.path().to_path_buf()]
            });
            {
                result.expect("immutable identity aliases");
                assert_eq!(
                    fs::read(destination.join("CACHEDIR.TAG")).expect("published target tag"),
                    b"Signature: 8a477f597d28d172789f06886806bc55\n"
                );
                for library in [
                    "liborigin-cccccccccccccccc.rlib",
                    "libconsumer-aaaaaaaaaaaaaaaa.rlib",
                ] {
                    assert_eq!(
                        fs::read(destination.join("debug/deps").join(library))
                            .expect("retained immutable aliases"),
                        b"dependency"
                    );
                }
            }
            assert_eq!(
                fs::read(fingerprint.join("lib-consumer")).expect("unchanged identity"),
                expected
            );
            assert_eq!(
                fs::read(donor.join("debug/deps/libconsumer-aaaaaaaaaaaaaaaa.rlib"))
                    .expect("unchanged donor"),
                b"dependency"
            );
        }

        pub(in crate::dependency_seed) fn copies_release_profile_fixture() -> LayoutFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let destination = root.join("destination");
            let origin = fixture_unit(&donor, "origin", "cccccccccccccccc", &[], false);
            let profile = donor.join("release");
            fs::create_dir_all(profile.parent().expect("profile parent")).expect("parents");
            fs::rename(donor.join("debug"), &profile).expect("profile layout");
            let depinfo = profile.join("deps/origin-cccccccccccccccc.d");
            let document = fs::read_to_string(&depinfo).expect("depinfo");
            fs::write(
                &depinfo,
                document.replace(
                    &donor.join("debug").display().to_string(),
                    &profile.display().to_string(),
                ),
            )
            .expect("native layout producers");
            let generated_root = donor.join("generated");
            let generated =
                fixture_unit(&generated_root, "generated", "dddddddddddddddd", &[], false);
            let generated_profile = donor.join("build");
            fs::rename(generated_root.join("debug"), &generated_profile)
                .expect("direct generated profile");
            let generated_depinfo = generated_profile.join("deps/generated-dddddddddddddddd.d");
            let generated_document =
                fs::read_to_string(&generated_depinfo).expect("generated depinfo");
            fs::write(
                &generated_depinfo,
                generated_document.replace(
                    &generated_root.join("debug").display().to_string(),
                    &generated_profile.display().to_string(),
                ),
            )
            .expect("generated producer paths");
            LayoutFixture {
                _temporary: temporary,
                root,
                donor,
                destination,
                origin,
                _profile: profile,
                generated,
            }
        }

        pub(in crate::dependency_seed) fn copies_custom_profile_fixture() -> LayoutFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let destination = root.join("destination");
            let origin = fixture_unit(&donor, "origin", "cccccccccccccccc", &[], false);
            let profile = donor.join("custom-profile");
            fs::create_dir_all(profile.parent().expect("profile parent")).expect("parents");
            fs::rename(donor.join("debug"), &profile).expect("profile layout");
            let depinfo = profile.join("deps/origin-cccccccccccccccc.d");
            let document = fs::read_to_string(&depinfo).expect("depinfo");
            fs::write(
                &depinfo,
                document.replace(
                    &donor.join("debug").display().to_string(),
                    &profile.display().to_string(),
                ),
            )
            .expect("native layout producers");
            let generated_root = donor.join("generated");
            let generated =
                fixture_unit(&generated_root, "generated", "dddddddddddddddd", &[], false);
            let generated_profile = donor.join("build");
            fs::rename(generated_root.join("debug"), &generated_profile)
                .expect("direct generated profile");
            let generated_depinfo = generated_profile.join("deps/generated-dddddddddddddddd.d");
            let generated_document =
                fs::read_to_string(&generated_depinfo).expect("generated depinfo");
            fs::write(
                &generated_depinfo,
                generated_document.replace(
                    &generated_root.join("debug").display().to_string(),
                    &generated_profile.display().to_string(),
                ),
            )
            .expect("generated producer paths");
            LayoutFixture {
                _temporary: temporary,
                root,
                donor,
                destination,
                origin,
                _profile: profile,
                generated,
            }
        }

        #[test]
        fn copies_release_profile() {
            let fixture = copies_release_profile_fixture();
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let destination = fixture.destination.clone();
            let origin = &fixture.origin;
            let generated = &fixture.generated;

            seed(
                &donor,
                &destination,
                &root,
                &[origin.path().to_path_buf(), generated.path().to_path_buf()],
            )
            .expect("nested profile");
            let library = PathBuf::from("release").join("deps/liborigin-cccccccccccccccc.rlib");
            assert_eq!(
                fs::read(destination.join(&library)).expect("retained library"),
                b"dependency"
            );
            assert_eq!(
                fs::symlink_metadata(destination.join("build"))
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );

            fs::write(destination.join(&library), b"private").expect("private write");
            assert_eq!(
                fs::read(donor.join(&library)).expect("unchanged donor"),
                b"dependency"
            );
        }

        #[test]
        fn copies_custom_profile() {
            let fixture = copies_custom_profile_fixture();
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let destination = fixture.destination.clone();
            let origin = &fixture.origin;
            let generated = &fixture.generated;

            seed(
                &donor,
                &destination,
                &root,
                &[origin.path().to_path_buf(), generated.path().to_path_buf()],
            )
            .expect("nested profile");
            let library =
                PathBuf::from("custom-profile").join("deps/liborigin-cccccccccccccccc.rlib");
            assert_eq!(
                fs::read(destination.join(&library)).expect("retained library"),
                b"dependency"
            );
            assert_eq!(
                fs::symlink_metadata(destination.join("build"))
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );

            fs::write(destination.join(&library), b"private").expect("private write");
            assert_eq!(
                fs::read(donor.join(&library)).expect("unchanged donor"),
                b"dependency"
            );
        }

        pub(in crate::dependency_seed) fn copies_llvm_cov_nested_profile_fixture() -> LayoutFixture
        {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let destination = root.join("destination");
            let origin = fixture_unit(&donor, "origin", "cccccccccccccccc", &[], false);
            let profile = donor.join("llvm-cov-target/debug");
            fs::create_dir_all(profile.parent().expect("profile parent")).expect("parents");
            fs::rename(donor.join("debug"), &profile).expect("profile layout");
            let depinfo = profile.join("deps/origin-cccccccccccccccc.d");
            let document = fs::read_to_string(&depinfo).expect("depinfo");
            fs::write(
                &depinfo,
                document.replace(
                    &donor.join("debug").display().to_string(),
                    &profile.display().to_string(),
                ),
            )
            .expect("native layout producers");
            let generated_root = donor.join("generated");
            let generated =
                fixture_unit(&generated_root, "generated", "dddddddddddddddd", &[], false);
            let generated_profile = donor.join("build");
            fs::rename(generated_root.join("debug"), &generated_profile)
                .expect("direct generated profile");
            let generated_depinfo = generated_profile.join("deps/generated-dddddddddddddddd.d");
            let generated_document =
                fs::read_to_string(&generated_depinfo).expect("generated depinfo");
            fs::write(
                &generated_depinfo,
                generated_document.replace(
                    &generated_root.join("debug").display().to_string(),
                    &generated_profile.display().to_string(),
                ),
            )
            .expect("generated producer paths");
            LayoutFixture {
                _temporary: temporary,
                root,
                donor,
                destination,
                origin,
                _profile: profile,
                generated,
            }
        }

        pub(in crate::dependency_seed) fn copies_recursive_nested_profile_fixture() -> LayoutFixture
        {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let destination = root.join("destination");
            let origin = fixture_unit(&donor, "origin", "cccccccccccccccc", &[], false);
            let profile = donor.join("nested/target/debug");
            fs::create_dir_all(profile.parent().expect("profile parent")).expect("parents");
            fs::rename(donor.join("debug"), &profile).expect("profile layout");
            let depinfo = profile.join("deps/origin-cccccccccccccccc.d");
            let document = fs::read_to_string(&depinfo).expect("depinfo");
            fs::write(
                &depinfo,
                document.replace(
                    &donor.join("debug").display().to_string(),
                    &profile.display().to_string(),
                ),
            )
            .expect("native layout producers");
            let generated_root = donor.join("generated");
            let generated =
                fixture_unit(&generated_root, "generated", "dddddddddddddddd", &[], false);
            let generated_profile = donor.join("build");
            fs::rename(generated_root.join("debug"), &generated_profile)
                .expect("direct generated profile");
            let generated_depinfo = generated_profile.join("deps/generated-dddddddddddddddd.d");
            let generated_document =
                fs::read_to_string(&generated_depinfo).expect("generated depinfo");
            fs::write(
                &generated_depinfo,
                generated_document.replace(
                    &generated_root.join("debug").display().to_string(),
                    &generated_profile.display().to_string(),
                ),
            )
            .expect("generated producer paths");
            LayoutFixture {
                _temporary: temporary,
                root,
                donor,
                destination,
                origin,
                _profile: profile,
                generated,
            }
        }

        #[test]
        fn copies_llvm_cov_nested_profile() {
            let fixture = copies_llvm_cov_nested_profile_fixture();
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let destination = fixture.destination.clone();
            let origin = &fixture.origin;
            let generated = &fixture.generated;

            seed(
                &donor,
                &destination,
                &root,
                &[origin.path().to_path_buf(), generated.path().to_path_buf()],
            )
            .expect("nested profile");
            let library =
                PathBuf::from("llvm-cov-target/debug").join("deps/liborigin-cccccccccccccccc.rlib");
            assert_eq!(
                fs::read(destination.join(&library)).expect("retained library"),
                b"dependency"
            );
            assert_eq!(
                fs::symlink_metadata(destination.join("build"))
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );

            assert_eq!(
                fs::read(destination.join("llvm-cov-target/CACHEDIR.TAG"))
                    .expect("nested Cargo tag"),
                b"Signature: 8a477f597d28d172789f06886806bc55\n"
            );

            fs::write(destination.join(&library), b"private").expect("private write");
            assert_eq!(
                fs::read(donor.join(&library)).expect("unchanged donor"),
                b"dependency"
            );
        }

        #[test]
        fn copies_recursive_nested_profile() {
            let fixture = copies_recursive_nested_profile_fixture();
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let destination = fixture.destination.clone();
            let origin = &fixture.origin;
            let generated = &fixture.generated;

            seed(
                &donor,
                &destination,
                &root,
                &[origin.path().to_path_buf(), generated.path().to_path_buf()],
            )
            .expect("nested profile");
            let library =
                PathBuf::from("nested/target/debug").join("deps/liborigin-cccccccccccccccc.rlib");
            assert_eq!(
                fs::read(destination.join(&library)).expect("retained library"),
                b"dependency"
            );
            assert_eq!(
                fs::symlink_metadata(destination.join("build"))
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );

            fs::write(destination.join(&library), b"private").expect("private write");
            assert_eq!(
                fs::read(donor.join(&library)).expect("unchanged donor"),
                b"dependency"
            );
        }

        pub(in crate::dependency_seed) fn copies_bound_modern_dependency_fixture() -> ModernFixture
        {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let destination = root.join("destination");
            let source = fixture_unit(&donor, "dependency", "000000000000abcd", &[], false);
            let unit = donor.join("debug/build/package/000000000000abcd");
            fs::create_dir_all(&unit).expect("modern unit");
            fs::rename(donor.join("debug/deps"), unit.join("out")).expect("modern outputs");
            fs::rename(
                donor.join("debug/.fingerprint/dependency-000000000000abcd"),
                unit.join("fingerprint"),
            )
            .expect("modern controls");
            let depinfo = unit.join("out/dependency-000000000000abcd.d");
            let document = fs::read_to_string(&depinfo).expect("depinfo");
            fs::write(
                &depinfo,
                document.replace(
                    &donor.join("debug/deps").display().to_string(),
                    &unit.join("out").display().to_string(),
                ),
            )
            .expect("modern producers");
            let alias: Option<tempfile::TempDir> = None;
            {}
            let mut immutable = vec![source.path().to_path_buf()];
            immutable.extend(alias.as_ref().map(|owner| owner.path().to_path_buf()));

            ModernFixture {
                _temporary: temporary,
                root,
                donor,
                destination,
                _source: source,
                _unit: unit,
                _alias: alias,
                immutable,
            }
        }

        pub(in crate::dependency_seed) fn refuses_modern_enclosing_hash_mismatch_fixture()
        -> ModernFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let destination = root.join("destination");
            let source = fixture_unit(&donor, "dependency", "000000000000abcd", &[], false);
            let unit = donor.join("debug/build/package/000000000000abcd");
            fs::create_dir_all(&unit).expect("modern unit");
            fs::rename(donor.join("debug/deps"), unit.join("out")).expect("modern outputs");
            fs::rename(
                donor.join("debug/.fingerprint/dependency-000000000000abcd"),
                unit.join("fingerprint"),
            )
            .expect("modern controls");
            let depinfo = unit.join("out/dependency-000000000000abcd.d");
            let document = fs::read_to_string(&depinfo).expect("depinfo");
            fs::write(
                &depinfo,
                document.replace(
                    &donor.join("debug/deps").display().to_string(),
                    &unit.join("out").display().to_string(),
                ),
            )
            .expect("modern producers");
            let alias: Option<tempfile::TempDir> = None;

            fs::rename(
                unit.join("out/dependency-000000000000abcd.d"),
                unit.join("out/dependency-000000000000abce.d"),
            )
            .expect("mismatched artifact");
            fs::rename(
                unit.join("out/libdependency-000000000000abcd.rlib"),
                unit.join("out/libdependency-000000000000abce.rlib"),
            )
            .expect("matching payload producer");
            let changed = unit.join("out/dependency-000000000000abce.d");
            fs::write(
                &changed,
                fs::read_to_string(&changed)
                    .expect("depinfo")
                    .replace("dependency-000000000000abcd", "dependency-000000000000abce"),
            )
            .expect("matching depinfo producer");
            let mut immutable = vec![source.path().to_path_buf()];
            immutable.extend(alias.as_ref().map(|owner| owner.path().to_path_buf()));

            ModernFixture {
                _temporary: temporary,
                root,
                donor,
                destination,
                _source: source,
                _unit: unit,
                _alias: alias,
                immutable,
            }
        }

        pub(in crate::dependency_seed) fn refuses_modern_nonlibrary_control_fixture()
        -> ModernFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let destination = root.join("destination");
            let source = fixture_unit(&donor, "dependency", "000000000000abcd", &[], false);
            let unit = donor.join("debug/build/package/000000000000abcd");
            fs::create_dir_all(&unit).expect("modern unit");
            fs::rename(donor.join("debug/deps"), unit.join("out")).expect("modern outputs");
            fs::rename(
                donor.join("debug/.fingerprint/dependency-000000000000abcd"),
                unit.join("fingerprint"),
            )
            .expect("modern controls");
            let depinfo = unit.join("out/dependency-000000000000abcd.d");
            let document = fs::read_to_string(&depinfo).expect("depinfo");
            fs::write(
                &depinfo,
                document.replace(
                    &donor.join("debug/deps").display().to_string(),
                    &unit.join("out").display().to_string(),
                ),
            )
            .expect("modern producers");
            let alias: Option<tempfile::TempDir> = None;

            fs::rename(
                unit.join("fingerprint/lib-dependency.json"),
                unit.join("fingerprint/test-lib-dependency.json"),
            )
            .expect("non-library fingerprint");
            fs::rename(
                unit.join("fingerprint/lib-dependency"),
                unit.join("fingerprint/test-lib-dependency"),
            )
            .expect("non-library identity");
            let mut immutable = vec![source.path().to_path_buf()];
            immutable.extend(alias.as_ref().map(|owner| owner.path().to_path_buf()));

            ModernFixture {
                _temporary: temporary,
                root,
                donor,
                destination,
                _source: source,
                _unit: unit,
                _alias: alias,
                immutable,
            }
        }

        pub(in crate::dependency_seed) fn refuses_modern_non_directory_control_fixture()
        -> ModernFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let destination = root.join("destination");
            let source = fixture_unit(&donor, "dependency", "000000000000abcd", &[], false);
            let unit = donor.join("debug/build/package/000000000000abcd");
            fs::create_dir_all(&unit).expect("modern unit");
            fs::rename(donor.join("debug/deps"), unit.join("out")).expect("modern outputs");
            fs::rename(
                donor.join("debug/.fingerprint/dependency-000000000000abcd"),
                unit.join("fingerprint"),
            )
            .expect("modern controls");
            let depinfo = unit.join("out/dependency-000000000000abcd.d");
            let document = fs::read_to_string(&depinfo).expect("depinfo");
            fs::write(
                &depinfo,
                document.replace(
                    &donor.join("debug/deps").display().to_string(),
                    &unit.join("out").display().to_string(),
                ),
            )
            .expect("modern producers");
            let alias: Option<tempfile::TempDir> = None;

            fs::remove_dir_all(unit.join("fingerprint")).expect("remove container");
            fs::write(unit.join("fingerprint"), b"not a directory").expect("malformed container");
            let mut immutable = vec![source.path().to_path_buf()];
            immutable.extend(alias.as_ref().map(|owner| owner.path().to_path_buf()));

            ModernFixture {
                _temporary: temporary,
                root,
                donor,
                destination,
                _source: source,
                _unit: unit,
                _alias: alias,
                immutable,
            }
        }

        pub(in crate::dependency_seed) fn refuses_mixed_partial_modern_library_fixture()
        -> ModernFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let destination = root.join("destination");
            let source = fixture_unit(&donor, "dependency", "000000000000abcd", &[], false);
            let unit = donor.join("debug/build/package/000000000000abcd");
            fs::create_dir_all(&unit).expect("modern unit");
            fs::rename(donor.join("debug/deps"), unit.join("out")).expect("modern outputs");
            fs::rename(
                donor.join("debug/.fingerprint/dependency-000000000000abcd"),
                unit.join("fingerprint"),
            )
            .expect("modern controls");
            let depinfo = unit.join("out/dependency-000000000000abcd.d");
            let document = fs::read_to_string(&depinfo).expect("depinfo");
            fs::write(
                &depinfo,
                document.replace(
                    &donor.join("debug/deps").display().to_string(),
                    &unit.join("out").display().to_string(),
                ),
            )
            .expect("modern producers");
            let alias = {
                Some({
                    let alias =
                        fixture_unit(&donor, "alias", "000000000000abce", &["dependency"], false);
                    fs::copy(
                        unit.join("fingerprint/lib-dependency"),
                        donor.join("debug/.fingerprint/alias-000000000000abce/lib-alias"),
                    )
                    .expect("identity alias");
                    fs::remove_file(unit.join("fingerprint/lib-dependency.json"))
                        .expect("incomplete library");
                    alias
                })
            };
            {}
            let mut immutable = vec![source.path().to_path_buf()];
            immutable.extend(alias.as_ref().map(|owner| owner.path().to_path_buf()));

            ModernFixture {
                _temporary: temporary,
                root,
                donor,
                destination,
                _source: source,
                _unit: unit,
                _alias: alias,
                immutable,
            }
        }

        pub(in crate::dependency_seed) fn refuses_modern_workspace_test_identity_alias_fixture()
        -> GraphFixture {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical fixture");
            let donor = root.join("donor");
            let destination = root.join("destination");
            let origin = fixture_unit(&donor, "origin", "cccccccccccccccc", &[], false);
            let consumer = fixture_unit(&donor, "consumer", "aaaaaaaaaaaaaaaa", &["origin"], false);
            let fingerprint = donor.join("debug/.fingerprint/consumer-aaaaaaaaaaaaaaaa");
            {
                fs::copy(
                    donor.join("debug/.fingerprint/origin-cccccccccccccccc/lib-origin"),
                    fingerprint.join("lib-consumer"),
                )
                .map(|_bytes| ())
            }
            .expect("invalid control fixture");
            {}
            {
                let origin_control = donor.join("debug/.fingerprint/origin-cccccccccccccccc");
                for suffix in ["", ".json"] {
                    fs::rename(
                        origin_control.join(format!("lib-origin{suffix}")),
                        origin_control.join(format!("test-lib-origin{suffix}")),
                    )
                    .expect("excluded mutable test unit identity alias");
                }
            }

            modern_mutable_alias(&donor);
            let expected = fs::read(fingerprint.join("lib-consumer")).expect("donor identity");

            GraphFixture {
                _temporary: temporary,
                root,
                donor,
                destination,
                origin,
                consumer,
                fingerprint,
                expected,
            }
        }

        /// Retains the exact mutable-unit identity while changing its Cargo layout.
        #[expect(
            clippy::single_call_fn,
            reason = "the mixed-layout alias oracle owns this conversion"
        )]
        fn modern_mutable_alias(donor: &Path) {
            let modern = donor.join("debug/build/package/cccccccccccccccc");
            let outputs = modern.join("out");
            fs::create_dir_all(&outputs).expect("modern mutable unit");
            for name in [
                "origin-cccccccccccccccc.d",
                "liborigin-cccccccccccccccc.rlib",
            ] {
                fs::rename(donor.join("debug/deps").join(name), outputs.join(name))
                    .expect("modern mutable output");
            }
            fs::rename(
                donor.join("debug/.fingerprint/origin-cccccccccccccccc"),
                modern.join("fingerprint"),
            )
            .expect("modern non-library controls");
            let depinfo = outputs.join("origin-cccccccccccccccc.d");
            fs::write(
                &depinfo,
                fs::read_to_string(&depinfo)
                    .expect("original producer")
                    .replace(
                        &donor.join("debug/deps").display().to_string(),
                        &outputs.display().to_string(),
                    ),
            )
            .expect("modern producer binding");
        }

        #[test]
        fn copies_bound_modern_dependency() {
            let fixture = copies_bound_modern_dependency_fixture();
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let destination = fixture.destination.clone();
            let immutable = fixture.immutable;

            let result = seed(&donor, &destination, &root, &immutable);
            {
                result.expect("bound modern dependency");
                assert_eq!(
                    fs::read(destination.join("CACHEDIR.TAG")).expect("published target tag"),
                    b"Signature: 8a477f597d28d172789f06886806bc55\n"
                );
                let library =
                    "debug/build/package/000000000000abcd/out/libdependency-000000000000abcd.rlib";
                assert_eq!(
                    fs::read(destination.join(library)).expect("private library"),
                    b"dependency"
                );
                fs::write(destination.join(library), b"private").expect("private write");
                assert_eq!(
                    fs::read(donor.join(library)).expect("preserved donor"),
                    b"dependency"
                );
            }
        }

        #[test]
        fn refuses_modern_enclosing_hash_mismatch() {
            let fixture = refuses_modern_enclosing_hash_mismatch_fixture();
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let destination = fixture.destination.clone();
            let immutable = fixture.immutable;

            let result = seed(&donor, &destination, &root, &immutable);
            {
                result.expect_err("foreign input is refused");
                assert_eq!(
                    fs::symlink_metadata(destination)
                        .expect_err("no published entry")
                        .kind(),
                    ErrorKind::NotFound
                );
            }
        }

        #[test]
        fn refuses_modern_nonlibrary_control() {
            let fixture = refuses_modern_nonlibrary_control_fixture();
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let destination = fixture.destination.clone();
            let immutable = fixture.immutable;

            let result = seed(&donor, &destination, &root, &immutable);
            {
                result.expect_err("foreign input is refused");
                assert_eq!(
                    fs::symlink_metadata(destination)
                        .expect_err("no published entry")
                        .kind(),
                    ErrorKind::NotFound
                );
            }
        }

        #[test]
        fn refuses_modern_non_directory_control() {
            let fixture = refuses_modern_non_directory_control_fixture();
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let destination = fixture.destination.clone();
            let immutable = fixture.immutable;

            let result = seed(&donor, &destination, &root, &immutable);
            {
                result.expect_err("foreign input is refused");
                assert_eq!(
                    fs::symlink_metadata(destination)
                        .expect_err("no published entry")
                        .kind(),
                    ErrorKind::NotFound
                );
            }
        }

        #[test]
        fn refuses_mixed_partial_modern_library() {
            let fixture = refuses_mixed_partial_modern_library_fixture();
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let destination = fixture.destination.clone();
            let immutable = fixture.immutable;

            let result = seed(&donor, &destination, &root, &immutable);
            {
                result.expect_err("foreign input is refused");
                assert_eq!(
                    fs::symlink_metadata(destination)
                        .expect_err("no published entry")
                        .kind(),
                    ErrorKind::NotFound
                );
            }
        }

        #[test]
        fn refuses_modern_workspace_test_identity_alias() {
            let fixture = refuses_modern_workspace_test_identity_alias_fixture();
            let root = fixture.root.clone();
            let donor = fixture.donor.clone();
            let destination = fixture.destination.clone();
            let consumer = &fixture.consumer;
            let fingerprint = fixture.fingerprint.clone();
            let expected = fixture.expected.clone();

            let result = seed(&donor, &destination, &root, &{
                vec![consumer.path().to_path_buf()]
            });

            result.expect_err("foreign input is refused");
            assert_eq!(
                fs::symlink_metadata(destination)
                    .expect_err("no published entry")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(
                fs::read(fingerprint.join("lib-consumer")).expect("unchanged identity"),
                expected
            );
            assert_eq!(
                fs::read(donor.join("debug/deps/libconsumer-aaaaaaaaaaaaaaaa.rlib"))
                    .expect("unchanged donor"),
                b"dependency"
            );
        }

        pub(in crate::dependency_seed) fn relocated_fixture(bytes: &[u8]) -> RelocatedFixture {
            let owned = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(owned.path()).expect("canonical root");
            let donor = root.join("donor");
            let source = fixture_unit(&donor, "dependency", "000000000000abcd", &[], false);
            fs::write(
                donor.join("debug/deps/libdependency-000000000000abcd.rlib"),
                bytes,
            )
            .expect("payload");
            let first = root.join("first");
            let paths = [
                "debug/deps/dependency-000000000000abcd.d",
                "debug/deps/libdependency-000000000000abcd.rlib",
                "debug/.fingerprint/dependency-000000000000abcd/lib-dependency",
                "debug/.fingerprint/dependency-000000000000abcd/lib-dependency.json",
            ];
            for relative in paths {
                let destination = first.join(relative);
                fs::create_dir_all(destination.parent().expect("parent")).expect("directories");
                fs::copy(donor.join(relative), destination)
                    .expect("independent first-copy arrangement");
            }
            fs::write(
                first.join("CACHEDIR.TAG"),
                b"Signature: 8a477f597d28d172789f06886806bc55\n",
            )
            .expect("standard tag");
            fs::remove_dir_all(donor).expect("original producer reaped");
            let second = root.join("second");
            RelocatedFixture {
                _owned: owned,
                root,
                first,
                second,
                source,
            }
        }

        pub(in crate::dependency_seed) fn foreign_producer_fixture(
            bytes: &[u8],
        ) -> RelocatedFixture {
            let fixture = relocated_fixture(bytes);
            let depinfo = fixture
                .first
                .join("debug/deps/dependency-000000000000abcd.d");
            let document = fs::read_to_string(&depinfo).expect("depinfo");
            fs::write(
                depinfo,
                document.replace(
                    "libdependency-000000000000abcd.rlib",
                    "libforeign-000000000000abcd.rlib",
                ),
            )
            .expect("foreign producer");
            fixture
        }

        #[test]
        fn copies_relocated_library() {
            let bytes: &[u8] = b"original";
            let fixture = relocated_fixture(bytes);
            let immutable = [fixture.source.path().to_path_buf()];
            let artifact = "debug/deps/libdependency-000000000000abcd.rlib";

            let result = seed(&fixture.first, &fixture.second, &fixture.root, &immutable);

            result.expect("relocated copy");
            assert_eq!(
                fs::read(fixture.second.join("CACHEDIR.TAG")).expect("published target tag"),
                b"Signature: 8a477f597d28d172789f06886806bc55\n"
            );
            assert_eq!(
                fs::read(fixture.second.join(artifact)).expect("second payload"),
                bytes
            );
            fs::write(fixture.second.join(artifact), b"private write").expect("private write");
            assert_eq!(
                fs::read(fixture.first.join(artifact)).expect("first unchanged"),
                bytes
            );
            assert_eq!(
                fs::symlink_metadata(fixture.root.join("donor"))
                    .expect_err("original reaped")
                    .kind(),
                ErrorKind::NotFound
            );
        }

        #[test]
        fn refuses_foreign_relocated_producer() {
            let bytes: &[u8] = b"original";
            let fixture = foreign_producer_fixture(bytes);
            let immutable = [fixture.source.path().to_path_buf()];
            let artifact = "debug/deps/libdependency-000000000000abcd.rlib";

            let result = seed(&fixture.first, &fixture.second, &fixture.root, &immutable);

            assert_eq!(
                result.expect_err("foreign producer").to_string(),
                "unsupported leaf producer"
            );
            assert_eq!(
                fs::symlink_metadata(&fixture.second)
                    .expect_err("second absent")
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(
                fs::read(fixture.first.join(artifact)).expect("first unchanged"),
                bytes
            );
            assert_eq!(
                fs::symlink_metadata(fixture.root.join("donor"))
                    .expect_err("original reaped")
                    .kind(),
                ErrorKind::NotFound
            );
        }
    }
}
#[cfg(test)]
#[expect(
    clippy::expect_used,
    clippy::inline_modules,
    reason = "generated caller contracts fail loudly on fixture errors"
)]
mod proptests {
    mod artifacts {
        mod new {
            use super::super::super::Artifacts;
            use proptest::prelude::*;
            use std::path::PathBuf;

            proptest! {
                #[test]
                fn preserves_every_captured_donor(name in "[a-z]{1,20}") {
                    let source = PathBuf::from(&name);
                    let artifacts = Artifacts::new(source.clone(), PathBuf::from("workspace"), Vec::new());
                    prop_assert_eq!(artifacts.source, source);
                    prop_assert!(artifacts.immutable_roots.is_empty());
                }
            }
        }

        mod copy_to {
            use super::super::super::{Artifacts, fixture_unit};
            use proptest::prelude::*;
            use std::fs;

            proptest! {
                #[test]
                fn copies_every_dependency_payload_without_shared_writes(bytes in prop::collection::vec(any::<u8>(), 0..100)) {
                    let root = tempfile::tempdir().expect("root");
                    let target = root.path().join("donor");
                    let immutable = fixture_unit(&target, "dependency", "000000000000abcd", &[], false);
                    let relative = "debug/deps/libdependency-000000000000abcd.rlib";
                    fs::write(target.join(relative), &bytes).expect("donor bytes");
                    let artifacts = Artifacts::new(target.clone(), root.path().to_path_buf(), vec![immutable.path().to_path_buf()]);
                    let worker = root.path().join("worker");
                    artifacts.copy_to(&worker).expect("copy");
                    let copied = fs::read(worker.join(relative)).expect("copied");
                    prop_assert_eq!(copied.as_slice(), bytes.as_slice());
                    fs::write(worker.join(relative), b"worker mutation").expect("private write");
                    prop_assert_eq!(fs::read(target.join(relative)).expect("donor"), bytes);
                }
            }
        }
    }
    mod immutable_roots {
        use proptest::prelude::*;
        use std::fs;

        proptest! {
            #[test]
            fn captures_existing_sources_for_each_generated_home(name in "[a-z]{1,12}") {
                let temporary = tempfile::tempdir().expect("Cargo home parent");
                let home = temporary.path().join(name);
                fs::create_dir_all(home.join("registry/src")).expect("registry");
                prop_assert_eq!(super::super::immutable_roots(&home), vec![fs::canonicalize(home.join("registry/src")).expect("canonical registry")]);
            }
        }
    }
    mod seed {
        use super::super::seed;
        use super::super::tests::seed::*;
        #[cfg(unix)]
        use alloc::collections::BTreeSet;
        use proptest::prelude::*;
        use proptest::test_runner::Config;
        use std::fs;
        use std::io::ErrorKind;
        #[cfg(unix)]
        use std::os::unix::fs::symlink;

        use std::path::PathBuf;
        const MAX_INDEXED_UNITS: u16 = 260;
        const HASH: u64 = 0xdddd_dddd_dddd_dddd;
        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_destination_without_parent_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_destination_without_parent_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_destination_without_name_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_destination_without_name_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_file_source_root_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_file_source_root_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_file_workspace_root_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_file_workspace_root_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_source_root_with_space_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_source_root_with_space_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_source_root_with_colon_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_source_root_with_colon_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_source_root_with_backslash_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_source_root_with_backslash_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_ancestor_destination_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_ancestor_destination_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_descendant_destination_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_descendant_destination_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_absent_dependency_container_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_absent_dependency_container_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_absent_fingerprint_container_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_absent_fingerprint_container_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_file_dependency_container_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_file_dependency_container_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_symlink_dependency_container_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_symlink_dependency_container_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_file_fingerprint_container_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_file_fingerprint_container_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_symlink_fingerprint_container_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_symlink_fingerprint_container_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(target_os = "linux")]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_non_unicode_depinfo_name_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_non_unicode_depinfo_name_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_depinfo_without_hash_separator_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_depinfo_without_hash_separator_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_short_depinfo_hash_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_short_depinfo_hash_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_non_hex_depinfo_hash_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_non_hex_depinfo_hash_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_duplicate_unit_hash_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_duplicate_unit_hash_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_malformed_fingerprint_json_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_malformed_fingerprint_json_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_non_array_dependency_graph_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_non_array_dependency_graph_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_short_unit_identity_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_short_unit_identity_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_non_hex_unit_identity_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_non_hex_unit_identity_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_dynamic_library_sibling_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_dynamic_library_sibling_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_absent_library_payloads_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_absent_library_payloads_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_directory_library_payload_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_directory_library_payload_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_unknown_control_name_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_unknown_control_name_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(target_os = "linux")]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_non_unicode_control_name_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_non_unicode_control_name_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_directory_optional_control_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_directory_optional_control_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_unsupported_target_directory_name_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_unsupported_target_directory_name_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_file_fingerprint_entry_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_file_fingerprint_entry_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_symlink_fingerprint_entry_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_symlink_fingerprint_entry_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_absent_source_root_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_absent_source_root_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_oversized_destination_name_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_oversized_destination_name_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_oversized_library_name_for_each_unit_hash(hash in any::<u64>()) {
                let fixture = seed_oversized_library_name_fixture(hash);

                let result = seed(&fixture.admission.donor, &fixture.admission.worker, &fixture.workspace, &[fixture.admission.source.path().to_path_buf()]);

                let error = result.expect_err("specific public seed refusal");
                prop_assert_eq!(error.kind(), fixture.expected_kind);
                prop_assert_eq!(error.to_string(), fixture.expected_error);
                for frame in &fixture.frames.directories {
                    let path = &frame.0;
                    let names = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained directory kind").is_dir());
                    let actual_names = fs::read_dir(path).expect("retained directory").map(|entry| entry.expect("entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(&actual_names, names);
                }
                for frame in &fixture.frames.files {
                    let path = &frame.0;
                    let bytes = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained file kind").is_file());
                    let actual_bytes = fs::read(path).expect("retained file bytes");
                    prop_assert_eq!(&actual_bytes, bytes);
                }
                for frame in &fixture.frames.links {
                    let path = &frame.0;
                    let target = &frame.1;
                    prop_assert!(fs::symlink_metadata(path).expect("retained link kind").is_symlink());
                    let actual_target = fs::read_link(path).expect("retained link target");
                    prop_assert_eq!(&actual_target, target);
                }
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(2))]
            #[test]
            fn refuses_nonregular_depinfo_for_each_sampled_kind(arrange in prop::sample::select::<fn() -> DepinfoReadFixture>(vec![
                directory_depinfo_read_fixture,
                || {
                    let admission = admission_fixture(HASH);
                    let retained = admission.owned.path().join("retained-depinfo");
                    fs::rename(&admission.depinfo, &retained).expect("retain valid depinfo bytes");
                    symlink(&retained, &admission.depinfo).expect("symlink depinfo");
                    DepinfoReadFixture {
                        admission,
                        kind: (false, false, true),
                        link: Ok(retained),
                        contents: Err(ErrorKind::NotADirectory),
                    }
                },
            ])) {
                let fixture = arrange();
                let admission = &fixture.admission;
                let frame = depinfo_read_frame(admission);
                let allowed = [admission.source.path().to_path_buf()];

                let result = seed(&admission.donor, &admission.worker, admission.owned.path(), &allowed);

                let error = result.expect_err("nonregular depinfo must refuse before parsing");
                prop_assert_eq!(error.kind(), ErrorKind::InvalidData);
                prop_assert_eq!(error.to_string(), "control must be a regular file");
                prop_assert_eq!(fs::symlink_metadata(&admission.worker).expect_err("no private target").kind(), ErrorKind::NotFound);
                let metadata = fs::symlink_metadata(&admission.depinfo).expect("depinfo kind retained");
                prop_assert_eq!((metadata.is_file(), metadata.is_dir(), metadata.file_type().is_symlink()), fixture.kind);
                let link = fs::read_link(&admission.depinfo).map_err(|link_error| link_error.kind());
                prop_assert_eq!(&link, &fixture.link);
                let contents = fs::read_dir(&admission.depinfo).map(|entries| entries.map(|entry| entry.expect("depinfo entry").file_name()).collect::<BTreeSet<_>>()).map_err(|directory_error| directory_error.kind());
                prop_assert_eq!(&contents, &fixture.contents);
                for (path, bytes) in frame.files {
                    prop_assert!(fs::symlink_metadata(&path).expect("input kind retained").is_file());
                    prop_assert_eq!(fs::read(&path).expect("input bytes retained"), bytes);
                }
                for (path, expected_names) in frame.directories {
                    prop_assert!(fs::symlink_metadata(&path).expect("directory kind retained").is_dir());
                    let names = fs::read_dir(&path).expect("input directory retained").map(|entry| entry.expect("input entry").file_name()).collect::<BTreeSet<_>>();
                    prop_assert_eq!(names, expected_names);
                }
            }
        }

        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_identity_control_after_exhausting_aggregate_for_each_payload(bytes in prop::collection::vec(any::<u8>(), 0..80)) {
            let fixture = admission_fixture(HASH);
            let limit: usize = 8 * 1024 * 1024;
            let depinfo = fs::read(&fixture.depinfo).expect("depinfo frame");
            let control = fixture.control.join("lib-dependency.json");
            let identity = fixture.control.join("lib-dependency");
            let mut identity_bytes = bytes;
            identity_bytes.push(b'x');
            let remaining = 0;
            let json_length = limit.checked_sub(0).expect("depinfo charge").checked_sub(remaining).expect("identity remainder");
            let mut json = vec![b' '; json_length];
            let prefix = b"{\"deps\":[]}";
            json.get_mut(..prefix.len()).expect("JSON room").copy_from_slice(prefix);
            fs::write(&control, &json).expect("padded JSON");
            fs::write(&identity, &identity_bytes).expect("identity stimulus");
            let library = fixture.donor.join("debug/deps/libdependency-dddddddddddddddd.rlib");
            let payload = fs::read(&library).expect("payload frame");
            let result = seed(&fixture.donor, &fixture.worker, fixture.owned.path(), &[fixture.source.path().to_path_buf()]);
            assert_eq!(result.expect_err("identity exceeds remaining aggregate").to_string(), "dependency aggregate control bytes exhausted");
            assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("no private root").kind(), ErrorKind::NotFound);
            assert_eq!(fs::symlink_metadata(fixture.worker.join("CACHEDIR.TAG")).expect_err("no private tag").kind(), ErrorKind::NotFound);
            assert_eq!(fs::read(control).expect("JSON retained"), json);
            assert_eq!(fs::read(identity).expect("identity retained"), identity_bytes);
            assert_eq!(fs::read(library).expect("library retained"), payload);
            assert_eq!(fs::read(&fixture.depinfo).expect("depinfo retained"), depinfo);
            assert_eq!(fs::read(fixture.source.path().join("lib.rs")).expect("source retained"), b"pub fn value() -> u8 { 7 }");
            assert_eq!(fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG")).expect_err("no donor tag").kind(), ErrorKind::NotFound);
            assert!(fs::symlink_metadata(&fixture.donor).expect("donor retained").is_dir());
            assert!(fs::symlink_metadata(fixture.owned.path()).expect("workspace retained").is_dir());
            }
        }

        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_identity_control_with_one_byte_short_aggregate_for_each_payload(bytes in prop::collection::vec(any::<u8>(), 0..80)) {
            let fixture = admission_fixture(HASH);
            let limit: usize = 8 * 1024 * 1024;
            let depinfo = fs::read(&fixture.depinfo).expect("depinfo frame");
            let control = fixture.control.join("lib-dependency.json");
            let identity = fixture.control.join("lib-dependency");
            let mut identity_bytes = bytes;
            identity_bytes.push(b'x');
            let remaining = identity_bytes.len().checked_sub(1).expect("nonempty identity");
            let json_length = limit.checked_sub(0).expect("depinfo charge").checked_sub(remaining).expect("identity remainder");
            let mut json = vec![b' '; json_length];
            let prefix = b"{\"deps\":[]}";
            json.get_mut(..prefix.len()).expect("JSON room").copy_from_slice(prefix);
            fs::write(&control, &json).expect("padded JSON");
            fs::write(&identity, &identity_bytes).expect("identity stimulus");
            let library = fixture.donor.join("debug/deps/libdependency-dddddddddddddddd.rlib");
            let payload = fs::read(&library).expect("payload frame");
            let result = seed(&fixture.donor, &fixture.worker, fixture.owned.path(), &[fixture.source.path().to_path_buf()]);
            assert_eq!(result.expect_err("identity exceeds remaining aggregate").to_string(), "dependency aggregate control bytes exhausted");
            assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("no private root").kind(), ErrorKind::NotFound);
            assert_eq!(fs::symlink_metadata(fixture.worker.join("CACHEDIR.TAG")).expect_err("no private tag").kind(), ErrorKind::NotFound);
            assert_eq!(fs::read(control).expect("JSON retained"), json);
            assert_eq!(fs::read(identity).expect("identity retained"), identity_bytes);
            assert_eq!(fs::read(library).expect("library retained"), payload);
            assert_eq!(fs::read(&fixture.depinfo).expect("depinfo retained"), depinfo);
            assert_eq!(fs::read(fixture.source.path().join("lib.rs")).expect("source retained"), b"pub fn value() -> u8 { 7 }");
            assert_eq!(fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG")).expect_err("no donor tag").kind(), ErrorKind::NotFound);
            assert!(fs::symlink_metadata(&fixture.donor).expect("donor retained").is_dir());
            assert!(fs::symlink_metadata(fixture.owned.path()).expect("workspace retained").is_dir());
            }
        }

        proptest! {
         #![proptest_config(Config::with_cases(16))]
         #[test]
         fn refuses_exact_control_aggregate_exhaustion_for_each_json_padding(padding in prop::sample::select(vec![b' ', b'\t', b'\r', b'\n'])) {
        let fixture = super::super::tests::seed::control_budget_fixture(0);
        let allowed = [fixture.immutable.path().to_path_buf()];
        let mut control_before = fs::read(&fixture.control).expect("control before");
        let prefix = b"{\"deps\":[]}";
        control_before.get_mut(prefix.len()..).expect("trailing JSON padding").fill(padding);
        fs::write(&fixture.control, &control_before).expect("generated valid JSON padding");
        let depinfo = fixture.donor.join("debug/deps/dependency-000000000000abcd.d");
        let depinfo_before = fs::read(&depinfo).expect("depinfo before");

        let result = super::super::seed(&fixture.donor, &fixture.worker, &fixture.root, &allowed);

        assert_eq!(result.expect_err("control admission").to_string(), "dependency aggregate control bytes exhausted");
        assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("worker absent").kind(), ErrorKind::NotFound);
        assert_eq!(fs::read(&fixture.control).expect("donor control"), control_before);
        assert_eq!(fs::read(depinfo).expect("depinfo preserved"), depinfo_before);
        assert_eq!(fs::read(fixture.donor.join("debug/deps/libdependency-000000000000abcd.rlib")).expect("donor library"), b"dependency");
        assert!(fs::symlink_metadata(&fixture.root).expect("root retained").is_dir());
        assert!(fs::symlink_metadata(&fixture.donor).expect("donor retained").is_dir());
        assert_eq!(fs::symlink_metadata(fixture.worker.join("CACHEDIR.TAG")).expect_err("no worker tag").kind(), ErrorKind::NotFound);

         }
        }

        proptest! {
         #![proptest_config(Config::with_cases(16))]
         #[test]
         fn refuses_individual_control_ceiling_plus_one_for_each_json_padding(padding in prop::sample::select(vec![b' ', b'\t', b'\r', b'\n'])) {
        let fixture = super::super::tests::seed::control_budget_fixture(1);
        let allowed = [fixture.immutable.path().to_path_buf()];
        let mut control_before = fs::read(&fixture.control).expect("control before");
        let prefix = b"{\"deps\":[]}";
        control_before.get_mut(prefix.len()..).expect("trailing JSON padding").fill(padding);
        fs::write(&fixture.control, &control_before).expect("generated valid JSON padding");
        let depinfo = fixture.donor.join("debug/deps/dependency-000000000000abcd.d");
        let depinfo_before = fs::read(&depinfo).expect("depinfo before");

        let result = super::super::seed(&fixture.donor, &fixture.worker, &fixture.root, &allowed);

        assert_eq!(result.expect_err("control admission").to_string(), "control exceeds read bound");
        assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("worker absent").kind(), ErrorKind::NotFound);
        assert_eq!(fs::read(&fixture.control).expect("donor control"), control_before);
        assert_eq!(fs::read(depinfo).expect("depinfo preserved"), depinfo_before);
        assert_eq!(fs::read(fixture.donor.join("debug/deps/libdependency-000000000000abcd.rlib")).expect("donor library"), b"dependency");
        assert!(fs::symlink_metadata(&fixture.root).expect("root retained").is_dir());
        assert!(fs::symlink_metadata(&fixture.donor).expect("donor retained").is_dir());
        assert_eq!(fs::symlink_metadata(fixture.worker.join("CACHEDIR.TAG")).expect_err("no worker tag").kind(), ErrorKind::NotFound);

         }
        }

        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn admits_exact_aggregate_control_bytes_for_each_opaque_payload(bytes in prop::collection::vec(any::<u8>(), 0..80)) {
            let fixture = admission_fixture(HASH);
            let limit: usize = 8 * 1024 * 1024;
            let controls = [fixture.control.join("lib-dependency.json"), fixture.control.join("lib-dependency")];
            let controls_before = controls.map(|path| { let control_bytes = fs::read(&path).expect("control frame"); (path, control_bytes) });
            let depinfo = fs::read(&fixture.depinfo).expect("depinfo frame");
            let charged = controls_before.iter().map(|control| control.1.len()).sum::<usize>().checked_mul(2).and_then(|control_length| depinfo.len().checked_add(control_length)).expect("small fixture controls");
            let opaque = fixture.control.join("output-lib-dependency");
            let mut expected = vec![0; limit.checked_sub(charged).expect("room for opaque control")];
            expected.get_mut(..bytes.len()).expect("generated prefix fits").copy_from_slice(&bytes);
            fs::write(&opaque, &expected).expect("opaque control");
            let library = fixture.donor.join("debug/deps/libdependency-dddddddddddddddd.rlib");
            let payload = fs::read(&library).expect("payload frame");
            let result = seed(&fixture.donor, &fixture.worker, fixture.owned.path(), &[fixture.source.path().to_path_buf()]);
            result.expect("exact aggregate admitted");
            assert_eq!(fs::read(fixture.worker.join("debug/.fingerprint/dependency-dddddddddddddddd/output-lib-dependency")).expect("private opaque copy"), expected);
            assert_eq!(fs::read(fixture.worker.join("debug/deps/libdependency-dddddddddddddddd.rlib")).expect("private library"), payload);
            assert_eq!(fs::read(fixture.worker.join("debug/deps/dependency-dddddddddddddddd.d")).expect("private depinfo"), depinfo);
            assert_eq!(fs::read(fixture.worker.join("CACHEDIR.TAG")).expect("private tag"), b"Signature: 8a477f597d28d172789f06886806bc55\n");
            for control in &controls_before { let path = &control.0; let expected_bytes = &control.1; let relative = path.strip_prefix(&fixture.donor).expect("relative control"); assert_eq!(fs::read(fixture.worker.join(relative)).expect("private control"), *expected_bytes); }
            for (path, expected_bytes) in controls_before { assert_eq!(fs::read(path).expect("unchanged control"), expected_bytes); }
            assert_eq!(fs::read(opaque).expect("unchanged opaque"), expected);
            assert_eq!(fs::read(library).expect("unchanged library"), payload);
            assert_eq!(fs::read(&fixture.depinfo).expect("unchanged depinfo"), depinfo);
            assert_eq!(fs::read(fixture.source.path().join("lib.rs")).expect("unchanged source"), b"pub fn value() -> u8 { 7 }");
            assert_eq!(fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG")).expect_err("no donor tag publication").kind(), ErrorKind::NotFound);
            }
        }

        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_aggregate_control_byte_after_ceiling_for_each_opaque_payload(bytes in prop::collection::vec(any::<u8>(), 0..80)) {
            let fixture = admission_fixture(HASH);
            let limit: usize = 8 * 1024 * 1024;
            let controls = [fixture.control.join("lib-dependency.json"), fixture.control.join("lib-dependency")];
            let controls_before = controls.map(|path| { let control_bytes = fs::read(&path).expect("control frame"); (path, control_bytes) });
            let depinfo = fs::read(&fixture.depinfo).expect("depinfo frame");
            let charged = controls_before.iter().map(|control| control.1.len()).sum::<usize>().checked_mul(2).and_then(|control_length| depinfo.len().checked_add(control_length)).expect("small fixture controls");
            let opaque = fixture.control.join("output-lib-dependency");
            let mut expected = vec![0; limit.checked_sub(charged).and_then(|remaining| remaining.checked_add(1)).expect("room plus sentinel")];
            expected.get_mut(..bytes.len()).expect("generated prefix fits").copy_from_slice(&bytes);
            fs::write(&opaque, &expected).expect("opaque control");
            let library = fixture.donor.join("debug/deps/libdependency-dddddddddddddddd.rlib");
            let payload = fs::read(&library).expect("payload frame");
            let result = seed(&fixture.donor, &fixture.worker, fixture.owned.path(), &[fixture.source.path().to_path_buf()]);
            assert_eq!(result.expect_err("one byte beyond aggregate").to_string(), "dependency aggregate control bytes exhausted");
            assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("no worker").kind(), ErrorKind::NotFound);
            for (path, expected_bytes) in controls_before { assert_eq!(fs::read(path).expect("unchanged control"), expected_bytes); }
            assert_eq!(fs::read(opaque).expect("unchanged opaque"), expected);
            assert_eq!(fs::read(library).expect("unchanged library"), payload);
            assert_eq!(fs::read(&fixture.depinfo).expect("unchanged depinfo"), depinfo);
            assert_eq!(fs::read(fixture.source.path().join("lib.rs")).expect("unchanged source"), b"pub fn value() -> u8 { 7 }");
            assert_eq!(fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG")).expect_err("no donor tag publication").kind(), ErrorKind::NotFound);
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_nonregular_library_control_for_each_unit_hash(bytes in prop::collection::vec(any::<u8>(), 0..80)) {
            let hash = HASH;
            let fixture = admission_fixture(hash);
            let control = fixture.control.join("lib-dependency.json");
            fs::write(&control, &bytes).expect("generated control bytes");
            let original = fs::read(&control).expect("original control");
            fs::remove_file(&control).expect("remove regular control");
            fs::create_dir_all(&control).expect("directory control");
            let retained_control = control.join("retained");
            fs::write(&retained_control, &original).expect("retain original");
            let depinfo = fs::read(&fixture.depinfo).expect("depinfo frame");
            let library = fixture.donor.join(format!("debug/deps/libdependency-{hash:016x}.rlib"));
            let payload = fs::read(&library).expect("payload frame");
            let result = seed(&fixture.donor, &fixture.worker, fixture.owned.path(), &[fixture.source.path().to_path_buf()]);
            let error = result.expect_err("nonregular control refused");
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "control must be a regular file");
            assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("no published target").kind(), ErrorKind::NotFound);
            assert_eq!(fs::read(retained_control).expect("original control retained"), original);
            assert_eq!(fs::read(&fixture.depinfo).expect("depinfo retained"), depinfo);
            assert_eq!(fs::read(library).expect("payload retained"), payload);
            assert_eq!(fs::read(fixture.source.path().join("lib.rs")).expect("source retained"), b"pub fn value() -> u8 { 7 }");
            assert_eq!(fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG")).expect_err("no donor tag publication").kind(), ErrorKind::NotFound);
            assert!(fs::symlink_metadata(control).expect("control kind retained").is_dir());
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_symlinked_library_control_for_each_unit_hash(bytes in prop::collection::vec(any::<u8>(), 0..80)) {
            let hash = HASH;
            let fixture = admission_fixture(hash);
            let control = fixture.control.join("lib-dependency.json");
            fs::write(&control, &bytes).expect("generated control bytes");
            let original = fs::read(&control).expect("original control");
            let retained_control = fixture.control.join("original.json");
            fs::rename(&control, &retained_control).expect("retain original");
            symlink(&retained_control, &control).expect("control alias");
            let depinfo = fs::read(&fixture.depinfo).expect("depinfo frame");
            let library = fixture.donor.join(format!("debug/deps/libdependency-{hash:016x}.rlib"));
            let payload = fs::read(&library).expect("payload frame");
            let result = seed(&fixture.donor, &fixture.worker, fixture.owned.path(), &[fixture.source.path().to_path_buf()]);
            let error = result.expect_err("nonregular control refused");
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "control must be a regular file");
            assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("no published target").kind(), ErrorKind::NotFound);
            assert_eq!(fs::read(retained_control).expect("original control retained"), original);
            assert_eq!(fs::read(&fixture.depinfo).expect("depinfo retained"), depinfo);
            assert_eq!(fs::read(library).expect("payload retained"), payload);
            assert_eq!(fs::read(fixture.source.path().join("lib.rs")).expect("source retained"), b"pub fn value() -> u8 { 7 }");
            assert_eq!(fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG")).expect_err("no donor tag publication").kind(), ErrorKind::NotFound);
            assert!(fs::symlink_metadata(control).expect("control kind retained").is_symlink());
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_non_unicode_depinfo_for_each_unit_hash(hash in any::<u64>()) {
            let fixture = admission_fixture(hash);
            let document = vec![255];
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [fixture.control.join("lib-dependency.json"), fixture.control.join("lib-dependency"), fixture.donor.join(format!("debug/deps/libdependency-{hash:016x}.rlib")), fixture.source.path().join("lib.rs")].map(|path| { let bytes = fs::read(&path).expect("retained input"); (path, bytes) });
            let result = seed(&fixture.donor, &fixture.worker, fixture.owned.path(), &[fixture.source.path().to_path_buf()]);
            let error = result.expect_err("invalid control");
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "non-Unicode Cargo depinfo");
            assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("no published entry").kind(), ErrorKind::NotFound);
            for (path, bytes) in retained { assert_eq!(fs::read(path).expect("retained input"), bytes); }
            assert_eq!(fs::read(&fixture.depinfo).expect("retained control"), document);
            assert_eq!(fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG")).expect_err("no donor tag publication").kind(), ErrorKind::NotFound);
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_backslash_depinfo_for_each_unit_hash(hash in any::<u64>()) {
            let fixture = admission_fixture(hash);
            let document = b"\\".to_vec();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [fixture.control.join("lib-dependency.json"), fixture.control.join("lib-dependency"), fixture.donor.join(format!("debug/deps/libdependency-{hash:016x}.rlib")), fixture.source.path().join("lib.rs")].map(|path| { let bytes = fs::read(&path).expect("retained input"); (path, bytes) });
            let result = seed(&fixture.donor, &fixture.worker, fixture.owned.path(), &[fixture.source.path().to_path_buf()]);
            let error = result.expect_err("invalid control");
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "unsupported leaf depinfo");
            assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("no published entry").kind(), ErrorKind::NotFound);
            for (path, bytes) in retained { assert_eq!(fs::read(path).expect("retained input"), bytes); }
            assert_eq!(fs::read(&fixture.depinfo).expect("retained control"), document);
            assert_eq!(fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG")).expect_err("no donor tag publication").kind(), ErrorKind::NotFound);
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_comment_depinfo_for_each_unit_hash(hash in any::<u64>()) {
            let fixture = admission_fixture(hash);
            let document = b"# unsupported".to_vec();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [fixture.control.join("lib-dependency.json"), fixture.control.join("lib-dependency"), fixture.donor.join(format!("debug/deps/libdependency-{hash:016x}.rlib")), fixture.source.path().join("lib.rs")].map(|path| { let bytes = fs::read(&path).expect("retained input"); (path, bytes) });
            let result = seed(&fixture.donor, &fixture.worker, fixture.owned.path(), &[fixture.source.path().to_path_buf()]);
            let error = result.expect_err("invalid control");
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "depinfo contains no source rules");
            assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("no published entry").kind(), ErrorKind::NotFound);
            for (path, bytes) in retained { assert_eq!(fs::read(path).expect("retained input"), bytes); }
            assert_eq!(fs::read(&fixture.depinfo).expect("retained control"), document);
            assert_eq!(fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG")).expect_err("no donor tag publication").kind(), ErrorKind::NotFound);
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_tab_depinfo_for_each_unit_hash(hash in any::<u64>()) {
            let fixture = admission_fixture(hash);
            let document = b"\t".to_vec();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [fixture.control.join("lib-dependency.json"), fixture.control.join("lib-dependency"), fixture.donor.join(format!("debug/deps/libdependency-{hash:016x}.rlib")), fixture.source.path().join("lib.rs")].map(|path| { let bytes = fs::read(&path).expect("retained input"); (path, bytes) });
            let result = seed(&fixture.donor, &fixture.worker, fixture.owned.path(), &[fixture.source.path().to_path_buf()]);
            let error = result.expect_err("invalid control");
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "unsupported leaf depinfo");
            assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("no published entry").kind(), ErrorKind::NotFound);
            for (path, bytes) in retained { assert_eq!(fs::read(path).expect("retained input"), bytes); }
            assert_eq!(fs::read(&fixture.depinfo).expect("retained control"), document);
            assert_eq!(fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG")).expect_err("no donor tag publication").kind(), ErrorKind::NotFound);
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_missing_rule_delimiter_for_each_unit_hash(hash in any::<u64>()) {
            let fixture = admission_fixture(hash);
            let document = b"missing delimiter".to_vec();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [fixture.control.join("lib-dependency.json"), fixture.control.join("lib-dependency"), fixture.donor.join(format!("debug/deps/libdependency-{hash:016x}.rlib")), fixture.source.path().join("lib.rs")].map(|path| { let bytes = fs::read(&path).expect("retained input"); (path, bytes) });
            let result = seed(&fixture.donor, &fixture.worker, fixture.owned.path(), &[fixture.source.path().to_path_buf()]);
            let error = result.expect_err("invalid control");
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "missing rule delimiter");
            assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("no published entry").kind(), ErrorKind::NotFound);
            for (path, bytes) in retained { assert_eq!(fs::read(path).expect("retained input"), bytes); }
            assert_eq!(fs::read(&fixture.depinfo).expect("retained control"), document);
            assert_eq!(fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG")).expect_err("no donor tag publication").kind(), ErrorKind::NotFound);
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_empty_rule_target_for_each_unit_hash(hash in any::<u64>()) {
            let fixture = admission_fixture(hash);
            let document = b": source".to_vec();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [fixture.control.join("lib-dependency.json"), fixture.control.join("lib-dependency"), fixture.donor.join(format!("debug/deps/libdependency-{hash:016x}.rlib")), fixture.source.path().join("lib.rs")].map(|path| { let bytes = fs::read(&path).expect("retained input"); (path, bytes) });
            let result = seed(&fixture.donor, &fixture.worker, fixture.owned.path(), &[fixture.source.path().to_path_buf()]);
            let error = result.expect_err("invalid control");
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "unsupported leaf rule");
            assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("no published entry").kind(), ErrorKind::NotFound);
            for (path, bytes) in retained { assert_eq!(fs::read(path).expect("retained input"), bytes); }
            assert_eq!(fs::read(&fixture.depinfo).expect("retained control"), document);
            assert_eq!(fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG")).expect_err("no donor tag publication").kind(), ErrorKind::NotFound);
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_space_in_rule_target_for_each_unit_hash(hash in any::<u64>()) {
            let fixture = admission_fixture(hash);
            let document = b"a b: source".to_vec();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [fixture.control.join("lib-dependency.json"), fixture.control.join("lib-dependency"), fixture.donor.join(format!("debug/deps/libdependency-{hash:016x}.rlib")), fixture.source.path().join("lib.rs")].map(|path| { let bytes = fs::read(&path).expect("retained input"); (path, bytes) });
            let result = seed(&fixture.donor, &fixture.worker, fixture.owned.path(), &[fixture.source.path().to_path_buf()]);
            let error = result.expect_err("invalid control");
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "unsupported leaf rule");
            assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("no published entry").kind(), ErrorKind::NotFound);
            for (path, bytes) in retained { assert_eq!(fs::read(path).expect("retained input"), bytes); }
            assert_eq!(fs::read(&fixture.depinfo).expect("retained control"), document);
            assert_eq!(fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG")).expect_err("no donor tag publication").kind(), ErrorKind::NotFound);
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_colon_in_dependencies_for_each_unit_hash(hash in any::<u64>()) {
            let fixture = admission_fixture(hash);
            let document = b"producer: source:other".to_vec();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [fixture.control.join("lib-dependency.json"), fixture.control.join("lib-dependency"), fixture.donor.join(format!("debug/deps/libdependency-{hash:016x}.rlib")), fixture.source.path().join("lib.rs")].map(|path| { let bytes = fs::read(&path).expect("retained input"); (path, bytes) });
            let result = seed(&fixture.donor, &fixture.worker, fixture.owned.path(), &[fixture.source.path().to_path_buf()]);
            let error = result.expect_err("invalid control");
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "unsupported leaf rule");
            assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("no published entry").kind(), ErrorKind::NotFound);
            for (path, bytes) in retained { assert_eq!(fs::read(path).expect("retained input"), bytes); }
            assert_eq!(fs::read(&fixture.depinfo).expect("retained control"), document);
            assert_eq!(fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG")).expect_err("no donor tag publication").kind(), ErrorKind::NotFound);
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_relative_phony_for_each_unit_hash(hash in any::<u64>()) {
            let fixture = admission_fixture(hash);
            let document = b"relative:".to_vec();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [fixture.control.join("lib-dependency.json"), fixture.control.join("lib-dependency"), fixture.donor.join(format!("debug/deps/libdependency-{hash:016x}.rlib")), fixture.source.path().join("lib.rs")].map(|path| { let bytes = fs::read(&path).expect("retained input"); (path, bytes) });
            let result = seed(&fixture.donor, &fixture.worker, fixture.owned.path(), &[fixture.source.path().to_path_buf()]);
            assert_eq!(result.expect_err("no admitted payload").to_string(), "no relocatable dependency units");
            assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("no published entry").kind(), ErrorKind::NotFound);
            for (path, bytes) in retained { assert_eq!(fs::read(path).expect("retained input"), bytes); }
            assert_eq!(fs::read(&fixture.depinfo).expect("retained control"), document);
            assert_eq!(fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG")).expect_err("no donor tag publication").kind(), ErrorKind::NotFound);
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_foreign_phony_for_each_unit_hash(hash in any::<u64>()) {
            let fixture = admission_fixture(hash);
            let document = format!("{}:", fixture.owned.path().display()).into_bytes();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [fixture.control.join("lib-dependency.json"), fixture.control.join("lib-dependency"), fixture.donor.join(format!("debug/deps/libdependency-{hash:016x}.rlib")), fixture.source.path().join("lib.rs")].map(|path| { let bytes = fs::read(&path).expect("retained input"); (path, bytes) });
            let result = seed(&fixture.donor, &fixture.worker, fixture.owned.path(), &[fixture.source.path().to_path_buf()]);
            assert_eq!(result.expect_err("no admitted payload").to_string(), "no relocatable dependency units");
            assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("no published entry").kind(), ErrorKind::NotFound);
            for (path, bytes) in retained { assert_eq!(fs::read(path).expect("retained input"), bytes); }
            assert_eq!(fs::read(&fixture.depinfo).expect("retained control"), document);
            assert_eq!(fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG")).expect_err("no donor tag publication").kind(), ErrorKind::NotFound);
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_aliased_phony_for_each_unit_hash(hash in any::<u64>()) {
            let fixture = admission_fixture(hash);
            let alias = fixture.owned.path().join("source-alias");
            symlink(fixture.source.path(), &alias).expect("alias");
            let document = format!("{}:", alias.display()).into_bytes();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [fixture.control.join("lib-dependency.json"), fixture.control.join("lib-dependency"), fixture.donor.join(format!("debug/deps/libdependency-{hash:016x}.rlib")), fixture.source.path().join("lib.rs")].map(|path| { let bytes = fs::read(&path).expect("retained input"); (path, bytes) });
            let result = seed(&fixture.donor, &fixture.worker, fixture.owned.path(), &[fixture.source.path().to_path_buf()]);
            assert_eq!(result.expect_err("no admitted payload").to_string(), "no relocatable dependency units");
            assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("no published entry").kind(), ErrorKind::NotFound);
            for (path, bytes) in retained { assert_eq!(fs::read(path).expect("retained input"), bytes); }
            assert_eq!(fs::read(&fixture.depinfo).expect("retained control"), document);
            assert_eq!(fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG")).expect_err("no donor tag publication").kind(), ErrorKind::NotFound);
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_foreign_producer_for_each_unit_hash(hash in any::<u64>()) {
            let fixture = admission_fixture(hash);
            let document = format!("foreign: {}", fixture.source.path().join("lib.rs").display()).into_bytes();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [fixture.control.join("lib-dependency.json"), fixture.control.join("lib-dependency"), fixture.donor.join(format!("debug/deps/libdependency-{hash:016x}.rlib")), fixture.source.path().join("lib.rs")].map(|path| { let bytes = fs::read(&path).expect("retained input"); (path, bytes) });
            let result = seed(&fixture.donor, &fixture.worker, fixture.owned.path(), &[fixture.source.path().to_path_buf()]);
            let error = result.expect_err("invalid control");
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "unsupported leaf producer");
            assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("no published entry").kind(), ErrorKind::NotFound);
            for (path, bytes) in retained { assert_eq!(fs::read(path).expect("retained input"), bytes); }
            assert_eq!(fs::read(&fixture.depinfo).expect("retained control"), document);
            assert_eq!(fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG")).expect_err("no donor tag publication").kind(), ErrorKind::NotFound);
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_missing_source_delimiter_for_each_unit_hash(hash in any::<u64>()) {
            let fixture = admission_fixture(hash);
            let document = format!("{}:source", fixture.depinfo.display()).into_bytes();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [fixture.control.join("lib-dependency.json"), fixture.control.join("lib-dependency"), fixture.donor.join(format!("debug/deps/libdependency-{hash:016x}.rlib")), fixture.source.path().join("lib.rs")].map(|path| { let bytes = fs::read(&path).expect("retained input"); (path, bytes) });
            let result = seed(&fixture.donor, &fixture.worker, fixture.owned.path(), &[fixture.source.path().to_path_buf()]);
            let error = result.expect_err("invalid control");
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "unsupported source delimiter");
            assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("no published entry").kind(), ErrorKind::NotFound);
            for (path, bytes) in retained { assert_eq!(fs::read(path).expect("retained input"), bytes); }
            assert_eq!(fs::read(&fixture.depinfo).expect("retained control"), document);
            assert_eq!(fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG")).expect_err("no donor tag publication").kind(), ErrorKind::NotFound);
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_empty_source_word_for_each_unit_hash(hash in any::<u64>()) {
            let fixture = admission_fixture(hash);
            let document = format!("{}:  source", fixture.depinfo.display()).into_bytes();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [fixture.control.join("lib-dependency.json"), fixture.control.join("lib-dependency"), fixture.donor.join(format!("debug/deps/libdependency-{hash:016x}.rlib")), fixture.source.path().join("lib.rs")].map(|path| { let bytes = fs::read(&path).expect("retained input"); (path, bytes) });
            let result = seed(&fixture.donor, &fixture.worker, fixture.owned.path(), &[fixture.source.path().to_path_buf()]);
            let error = result.expect_err("invalid control");
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "empty source path");
            assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("no published entry").kind(), ErrorKind::NotFound);
            for (path, bytes) in retained { assert_eq!(fs::read(path).expect("retained input"), bytes); }
            assert_eq!(fs::read(&fixture.depinfo).expect("retained control"), document);
            assert_eq!(fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG")).expect_err("no donor tag publication").kind(), ErrorKind::NotFound);
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_missing_source_for_each_unit_hash(hash in any::<u64>()) {
            let fixture = admission_fixture(hash);
            let document = format!("{}: {}", fixture.depinfo.display(), fixture.source.path().join("missing").display()).into_bytes();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [fixture.control.join("lib-dependency.json"), fixture.control.join("lib-dependency"), fixture.donor.join(format!("debug/deps/libdependency-{hash:016x}.rlib")), fixture.source.path().join("lib.rs")].map(|path| { let bytes = fs::read(&path).expect("retained input"); (path, bytes) });
            let result = seed(&fixture.donor, &fixture.worker, fixture.owned.path(), &[fixture.source.path().to_path_buf()]);
            assert_eq!(result.expect_err("no admitted payload").to_string(), "no relocatable dependency units");
            assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("no published entry").kind(), ErrorKind::NotFound);
            for (path, bytes) in retained { assert_eq!(fs::read(path).expect("retained input"), bytes); }
            assert_eq!(fs::read(&fixture.depinfo).expect("retained control"), document);
            assert_eq!(fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG")).expect_err("no donor tag publication").kind(), ErrorKind::NotFound);
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_relative_source_for_each_unit_hash(hash in any::<u64>()) {
            let fixture = admission_fixture(hash);
            let document = format!("{}: .", fixture.depinfo.display()).into_bytes();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [fixture.control.join("lib-dependency.json"), fixture.control.join("lib-dependency"), fixture.donor.join(format!("debug/deps/libdependency-{hash:016x}.rlib")), fixture.source.path().join("lib.rs")].map(|path| { let bytes = fs::read(&path).expect("retained input"); (path, bytes) });
            let result = seed(&fixture.donor, &fixture.worker, fixture.owned.path(), &[fixture.source.path().to_path_buf()]);
            assert_eq!(result.expect_err("no admitted payload").to_string(), "no relocatable dependency units");
            assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("no published entry").kind(), ErrorKind::NotFound);
            for (path, bytes) in retained { assert_eq!(fs::read(path).expect("retained input"), bytes); }
            assert_eq!(fs::read(&fixture.depinfo).expect("retained control"), document);
            assert_eq!(fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG")).expect_err("no donor tag publication").kind(), ErrorKind::NotFound);
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_aliased_source_for_each_unit_hash(hash in any::<u64>()) {
            let fixture = admission_fixture(hash);
            let alias = fixture.owned.path().join("source-alias");
            symlink(fixture.source.path(), &alias).expect("alias");
            let document = format!("{}: {}", fixture.depinfo.display(), alias.join("lib.rs").display()).into_bytes();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [fixture.control.join("lib-dependency.json"), fixture.control.join("lib-dependency"), fixture.donor.join(format!("debug/deps/libdependency-{hash:016x}.rlib")), fixture.source.path().join("lib.rs")].map(|path| { let bytes = fs::read(&path).expect("retained input"); (path, bytes) });
            let result = seed(&fixture.donor, &fixture.worker, fixture.owned.path(), &[fixture.source.path().to_path_buf()]);
            assert_eq!(result.expect_err("no admitted payload").to_string(), "no relocatable dependency units");
            assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("no published entry").kind(), ErrorKind::NotFound);
            for (path, bytes) in retained { assert_eq!(fs::read(path).expect("retained input"), bytes); }
            assert_eq!(fs::read(&fixture.depinfo).expect("retained control"), document);
            assert_eq!(fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG")).expect_err("no donor tag publication").kind(), ErrorKind::NotFound);
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_workspace_source_for_each_unit_hash(hash in any::<u64>()) {
            let fixture = admission_fixture(hash);
            let workspace_source = fixture.owned.path().join("lib.rs");
            fs::write(&workspace_source, b"workspace").expect("workspace source");
            let document = format!("{}: {}", fixture.depinfo.display(), workspace_source.display()).into_bytes();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [fixture.control.join("lib-dependency.json"), fixture.control.join("lib-dependency"), fixture.donor.join(format!("debug/deps/libdependency-{hash:016x}.rlib")), fixture.source.path().join("lib.rs")].map(|path| { let bytes = fs::read(&path).expect("retained input"); (path, bytes) });
            let result = seed(&fixture.donor, &fixture.worker, fixture.owned.path(), &[fixture.source.path().to_path_buf(), fixture.owned.path().to_path_buf()]);
            assert_eq!(result.expect_err("no admitted payload").to_string(), "no relocatable dependency units");
            assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("no published entry").kind(), ErrorKind::NotFound);
            for (path, bytes) in retained { assert_eq!(fs::read(path).expect("retained input"), bytes); }
            assert_eq!(fs::read(&fixture.depinfo).expect("retained control"), document);
            assert_eq!(fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG")).expect_err("no donor tag publication").kind(), ErrorKind::NotFound);
            assert_eq!(fs::read(workspace_source).expect("mutable workspace source retained"), b"workspace");
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_donor_source_for_each_unit_hash(hash in any::<u64>()) {
            let fixture = admission_fixture(hash);
            let workspace = tempfile::tempdir().expect("separate workspace");
            let workspace_path = fs::canonicalize(workspace.path()).expect("workspace root");
            let document = format!("{}: {}", fixture.depinfo.display(), fixture.donor.join("debug/deps").display()).into_bytes();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [fixture.control.join("lib-dependency.json"), fixture.control.join("lib-dependency"), fixture.donor.join(format!("debug/deps/libdependency-{hash:016x}.rlib")), fixture.source.path().join("lib.rs")].map(|path| { let bytes = fs::read(&path).expect("retained input"); (path, bytes) });
            let result = seed(&fixture.donor, &fixture.worker, &workspace_path, &[fixture.source.path().to_path_buf(), fixture.donor.clone()]);
            assert_eq!(result.expect_err("no admitted payload").to_string(), "no relocatable dependency units");
            assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("no published entry").kind(), ErrorKind::NotFound);
            for (path, bytes) in retained { assert_eq!(fs::read(path).expect("retained input"), bytes); }
            assert_eq!(fs::read(&fixture.depinfo).expect("retained control"), document);
            assert_eq!(fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG")).expect_err("no donor tag publication").kind(), ErrorKind::NotFound);
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_unallowlisted_source_for_each_unit_hash(hash in any::<u64>()) {
            let fixture = admission_fixture(hash);
            let workspace = tempfile::tempdir().expect("separate workspace");
            let workspace_path = fs::canonicalize(workspace.path()).expect("workspace root");
            let document = format!("{}: {}", fixture.depinfo.display(), fixture.owned.path().display()).into_bytes();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [fixture.control.join("lib-dependency.json"), fixture.control.join("lib-dependency"), fixture.donor.join(format!("debug/deps/libdependency-{hash:016x}.rlib")), fixture.source.path().join("lib.rs")].map(|path| { let bytes = fs::read(&path).expect("retained input"); (path, bytes) });
            let result = seed(&fixture.donor, &fixture.worker, &workspace_path, &[fixture.source.path().to_path_buf()]);
            assert_eq!(result.expect_err("no admitted payload").to_string(), "no relocatable dependency units");
            assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("no published entry").kind(), ErrorKind::NotFound);
            for (path, bytes) in retained { assert_eq!(fs::read(path).expect("retained input"), bytes); }
            assert_eq!(fs::read(&fixture.depinfo).expect("retained control"), document);
            assert_eq!(fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG")).expect_err("no donor tag publication").kind(), ErrorKind::NotFound);
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_source_free_depinfo_for_each_unit_hash(hash in any::<u64>()) {
            let fixture = admission_fixture(hash);
            let document = format!("{}:", fixture.source.path().join("lib.rs").display()).into_bytes();
            fs::write(&fixture.depinfo, &document).expect("arranged control");
            let retained = [fixture.control.join("lib-dependency.json"), fixture.control.join("lib-dependency"), fixture.donor.join(format!("debug/deps/libdependency-{hash:016x}.rlib")), fixture.source.path().join("lib.rs")].map(|path| { let bytes = fs::read(&path).expect("retained input"); (path, bytes) });
            let result = seed(&fixture.donor, &fixture.worker, fixture.owned.path(), &[fixture.source.path().to_path_buf()]);
            let error = result.expect_err("invalid control");
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "depinfo contains no source rules");
            assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("no published entry").kind(), ErrorKind::NotFound);
            for (path, bytes) in retained { assert_eq!(fs::read(path).expect("retained input"), bytes); }
            assert_eq!(fs::read(&fixture.depinfo).expect("retained control"), document);
            assert_eq!(fs::symlink_metadata(fixture.donor.join("CACHEDIR.TAG")).expect_err("no donor tag publication").kind(), ErrorKind::NotFound);
            }
        }

        const CASE_0: u8 = 0;
        const CASE_1: u8 = 1;
        const CASE_2: u8 = 2;
        const CASE_3: u8 = 3;
        const CASE_4: u8 = 4;
        const CASE_5: u8 = 5;
        const CASE_6: u8 = 6;
        const CASE_7: u8 = 7;
        const CASE_8: u8 = 8;

        const CASE_9: u8 = 9;
        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_a_missing_indexed_fingerprint(hash in any::<u64>()) {
                let fixture = super::super::tests::seed::admission_fixture(hash);
                let before = fs::read(&fixture.depinfo).expect("depinfo before refusal");
                fs::remove_dir_all(&fixture.control).expect("remove fingerprint");
                let result = super::super::seed(&fixture.donor, &fixture.worker, fixture.owned.path(), &[fixture.source.path().to_path_buf()]);
                assert_eq!(result.expect_err("refused admission").to_string(), "missing Cargo fingerprint");
                assert_eq!(fs::symlink_metadata(fixture.worker).expect_err("no published entry").kind(), ErrorKind::NotFound);
                assert_eq!(fs::read(&fixture.depinfo).expect("depinfo retained"), before);
                assert_eq!(fs::read(fixture.source.path().join("lib.rs")).expect("source retained"), b"pub fn value() -> u8 { 7 }");
            }
        }

        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_an_ambiguous_indexed_fingerprint(hash in any::<u64>()) {
                let fixture = super::super::tests::seed::admission_fixture(hash);
                let before = fs::read(&fixture.depinfo).expect("depinfo before refusal");
                let duplicate = fixture.donor.join(format!("debug/.fingerprint/other-{hash:016x}"));
                fs::create_dir_all(&duplicate).expect("second fingerprint directory");
                let result = super::super::seed(&fixture.donor, &fixture.worker, fixture.owned.path(), &[fixture.source.path().to_path_buf()]);
                assert_eq!(result.expect_err("refused admission").to_string(), "ambiguous Cargo fingerprint");
                assert_eq!(fs::symlink_metadata(fixture.worker).expect_err("no published entry").kind(), ErrorKind::NotFound);
                assert_eq!(fs::read(&fixture.depinfo).expect("depinfo retained"), before);
                assert_eq!(fs::read(fixture.source.path().join("lib.rs")).expect("source retained"), b"pub fn value() -> u8 { 7 }");
            }
        }

        proptest! {
         #![proptest_config(Config::with_cases(2))]
         #[test]
         fn copies_every_indexed_unit_for_each_generated_input(count in 257..=MAX_INDEXED_UNITS) {
        let fixture = copies_every_indexed_unit_fixture(count);
        let root = fixture.root.clone();
        let donor = fixture.donor.clone();
        let worker = fixture.worker.clone();
        let immutable = fixture.immutable;

        seed(&donor, &worker, &root, &immutable).expect("bounded unique-unit index");
                    for index in 0..count {
                        let relative = format!("debug/deps/libu{index:07}-{index:016x}.rlib");
                        assert_eq!(
                            fs::read(worker.join(&relative)).expect("each admitted unit"),
                            b"dependency"
                        );
                        assert_eq!(
                            fs::read(donor.join(relative)).expect("donor unchanged"),
                            b"dependency"
                        );
                    }

         }
        }

        proptest! {
                 #[test]
                 fn copies_immutable_leaf_for_each_generated_input(bytes in prop::collection::vec(any::<u8>(), 0..80)) {
                let fixture = copies_immutable_leaf_fixture(&bytes);
                let root = fixture.root.clone();
                let donor = fixture.donor.clone();
                let destination = fixture.destination.clone();
                let artifact = fixture.artifact;
                let allowed = fixture.allowed.clone();

                let result = seed(&donor, &destination, &root, &allowed);

                                result.expect("eligible leaf beside a workspace test unit");
        assert_eq!(fs::read(destination.join("CACHEDIR.TAG")).expect("published target tag"), b"Signature: 8a477f597d28d172789f06886806bc55\n");
                                assert_eq!(fs::symlink_metadata(destination
                                        .join("debug/deps/workspace-000000000000abce.d")).expect_err("no published entry").kind(), ErrorKind::NotFound);
                                assert_eq!(fs::symlink_metadata(destination
                                        .join("debug/.fingerprint/workspace-000000000000abce")).expect_err("no published entry").kind(), ErrorKind::NotFound);
                                assert_eq!(
                                    fs::read(destination.join(artifact)).expect("private copy"),
                                    bytes
                                );
                                fs::write(destination.join(artifact), b"changed").expect("private write");
                            assert_eq!(
                                fs::read(donor.join(artifact)).expect("unchanged donor"),
                                bytes
                            );

                 }
                }

        proptest! {
         #[test]
         fn refuses_non_leaf_dependency_for_each_generated_input(bytes in prop::collection::vec(any::<u8>(), 0..80)) {
        let fixture = refuses_non_leaf_dependency_fixture(&bytes);
        let root = fixture.root.clone();
        let donor = fixture.donor.clone();
        let destination = fixture.destination.clone();
        let artifact = fixture.artifact;
        let allowed = fixture.allowed.clone();

        let result = seed(&donor, &destination, &root, &allowed);
                    {
                        result.expect_err("foreign input is refused");
                        {
                            assert_eq!(fs::symlink_metadata(destination).expect_err("no published entry").kind(), ErrorKind::NotFound);
                        }
                    }
                    assert_eq!(
                        fs::read(donor.join(artifact)).expect("unchanged donor"),
                        bytes
                    );

         }
        }

        proptest! {
         #[test]
         fn refuses_mutable_leaf_for_each_generated_input(bytes in prop::collection::vec(any::<u8>(), 0..80)) {
        let fixture = refuses_mutable_leaf_fixture(&bytes);
        let root = fixture.root.clone();
        let donor = fixture.donor.clone();
        let destination = fixture.destination.clone();
        let artifact = fixture.artifact;
        let allowed = fixture.allowed.clone();

        let result = seed(&donor, &destination, &root, &allowed);
                    {
                        result.expect_err("foreign input is refused");
                        {
                            assert_eq!(fs::symlink_metadata(destination).expect_err("no published entry").kind(), ErrorKind::NotFound);
                        }
                    }
                    assert_eq!(
                        fs::read(donor.join(artifact)).expect("unchanged donor"),
                        bytes
                    );

         }
        }

        proptest! {
         #[test]
         fn preserves_existing_leaf_destination_for_each_generated_input(bytes in prop::collection::vec(any::<u8>(), 0..80)) {
        let fixture = preserves_existing_leaf_destination_fixture(&bytes);
        let root = fixture.root.clone();
        let donor = fixture.donor.clone();
        let destination = fixture.destination.clone();
        let artifact = fixture.artifact;
        let allowed = fixture.allowed.clone();

        let result = seed(&donor, &destination, &root, &allowed);
                    {
                        result.expect_err("foreign input is refused");
                        {
                            assert_eq!(fs::read(&destination).expect("preserved"), b"preserved");
                        }
                    }
                    assert_eq!(
                        fs::read(donor.join(artifact)).expect("unchanged donor"),
                        bytes
                    );

         }
        }

        proptest! {
         #[test]
         fn refuses_mutable_non_leaf_for_each_generated_input(bytes in prop::collection::vec(any::<u8>(), 0..80)) {
        let fixture = refuses_mutable_non_leaf_fixture(&bytes);
        let root = fixture.root.clone();
        let donor = fixture.donor.clone();
        let destination = fixture.destination.clone();
        let artifact = fixture.artifact;
        let allowed = fixture.allowed.clone();

        let result = seed(&donor, &destination, &root, &allowed);
                    {
                        result.expect_err("foreign input is refused");
                        {
                            assert_eq!(fs::symlink_metadata(destination).expect_err("no published entry").kind(), ErrorKind::NotFound);
                        }
                    }
                    assert_eq!(
                        fs::read(donor.join(artifact)).expect("unchanged donor"),
                        bytes
                    );

         }
        }

        proptest! {
         #[test]
         fn preserves_existing_non_leaf_destination_for_each_generated_input(bytes in prop::collection::vec(any::<u8>(), 0..80)) {
        let fixture = preserves_existing_non_leaf_destination_fixture(&bytes);
        let root = fixture.root.clone();
        let donor = fixture.donor.clone();
        let destination = fixture.destination.clone();
        let artifact = fixture.artifact;
        let allowed = fixture.allowed.clone();

        let result = seed(&donor, &destination, &root, &allowed);
                    {
                        result.expect_err("foreign input is refused");
                        {
                            assert_eq!(fs::read(&destination).expect("preserved"), b"preserved");
                        }
                    }
                    assert_eq!(
                        fs::read(donor.join(artifact)).expect("unchanged donor"),
                        bytes
                    );

         }
        }

        proptest! {
         #[test]
         fn preserves_existing_mutable_leaf_destination_for_each_generated_input(bytes in prop::collection::vec(any::<u8>(), 0..80)) {
        let fixture = preserves_existing_mutable_leaf_destination_fixture(&bytes);
        let root = fixture.root.clone();
        let donor = fixture.donor.clone();
        let destination = fixture.destination.clone();
        let artifact = fixture.artifact;
        let allowed = fixture.allowed.clone();

        let result = seed(&donor, &destination, &root, &allowed);
                    {
                        result.expect_err("foreign input is refused");
                        {
                            assert_eq!(fs::read(&destination).expect("preserved"), b"preserved");
                        }
                    }
                    assert_eq!(
                        fs::read(donor.join(artifact)).expect("unchanged donor"),
                        bytes
                    );

         }
        }

        proptest! {
         #[test]
         fn preserves_existing_mutable_non_leaf_destination_for_each_generated_input(bytes in prop::collection::vec(any::<u8>(), 0..80)) {
        let fixture = preserves_existing_mutable_non_leaf_destination_fixture(&bytes);
        let root = fixture.root.clone();
        let donor = fixture.donor.clone();
        let destination = fixture.destination.clone();
        let artifact = fixture.artifact;
        let allowed = fixture.allowed.clone();

        let result = seed(&donor, &destination, &root, &allowed);
                    {
                        result.expect_err("foreign input is refused");
                        {
                            assert_eq!(fs::read(&destination).expect("preserved"), b"preserved");
                        }
                    }
                    assert_eq!(
                        fs::read(donor.join(artifact)).expect("unchanged donor"),
                        bytes
                    );

         }
        }

        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_an_empty_known_non_library_target(hash in any::<u64>()) {
                let fixture = super::super::tests::seed::admission_fixture(hash);
                let rejected = fixture.control.join("bin-.json");
                fs::rename(fixture.control.join("lib-dependency.json"), &rejected).expect("non-library control");
                fs::rename(fixture.control.join("lib-dependency"), rejected.with_extension(""))
                    .expect("non-library digest");
                let before = fs::read(&rejected).expect("control before refusal");
                let result = super::super::seed(&fixture.donor, &fixture.worker, fixture.owned.path(), &[]);
                assert_eq!(result.expect_err("refused admission").to_string(), "unknown non-library unit control");
                assert_eq!(fs::symlink_metadata(fixture.worker).expect_err("no published entry").kind(), ErrorKind::NotFound);
                assert_eq!(fs::read(&rejected).expect("control retained"), before);
                assert_eq!(fs::read(fixture.source.path().join("lib.rs")).expect("source retained"), b"pub fn value() -> u8 { 7 }");
            }
        }

        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn refuses_an_invalid_known_non_library_target(suffix in "[a-z]{1,8}") {
                let fixture = super::super::tests::seed::admission_fixture(HASH);
                let rejected = fixture.control.join(format!("test-bin-{suffix}.invalid.json"));
                fs::rename(fixture.control.join("lib-dependency.json"), &rejected).expect("non-library control");
                fs::rename(fixture.control.join("lib-dependency"), rejected.with_extension(""))
                    .expect("non-library digest");
                let before = fs::read(&rejected).expect("control before refusal");
                let result = super::super::seed(&fixture.donor, &fixture.worker, fixture.owned.path(), &[]);
                assert_eq!(result.expect_err("refused admission").to_string(), "unknown non-library unit control");
                assert_eq!(fs::symlink_metadata(fixture.worker).expect_err("no published entry").kind(), ErrorKind::NotFound);
                assert_eq!(fs::read(&rejected).expect("control retained"), before);
                assert_eq!(fs::read(fixture.source.path().join("lib.rs")).expect("source retained"), b"pub fn value() -> u8 { 7 }");
            }
        }

        proptest! {
                 #![proptest_config(Config::with_cases(7))]
                 #[test]
                 fn excludes_workspace_test_library_for_each_generated_input(_case in CASE_0..CASE_1) {
                let fixture = excludes_workspace_test_library_fixture();
                let root = fixture.root.clone();
                let donor = fixture.donor.clone();
                let worker = fixture.worker.clone();
                let plain = &fixture.plain;
                let workspace = &fixture.workspace;
                let consumer = &fixture.consumer;
                let control_root = fixture.control_root.clone();
                let name = fixture.name;

                let result = seed(
                                &donor,
                                &worker,
                                &root,
                                &[plain.path().to_path_buf(), consumer.path().to_path_buf()],
                            );

                                result.expect("independent dependency retained");
        assert_eq!(fs::read(worker.join("CACHEDIR.TAG")).expect("published target tag"), b"Signature: 8a477f597d28d172789f06886806bc55\n");
                                assert_eq!(
                                    fs::read(worker.join("debug/deps/libplain-dddddddddddddddd.rlib"))
                                        .expect("plain dependency"),
                                    b"dependency"
                                );
                                for artifact in ["workspace-cccccccccccccccc", "consumer-aaaaaaaaaaaaaaaa"] {
                                    assert_eq!(fs::symlink_metadata(worker
                                            .join(format!("debug/deps/lib{artifact}.rlib"))).expect_err("no published entry").kind(), ErrorKind::NotFound);
                                }
                                fs::write(
                                    worker.join("debug/deps/libplain-dddddddddddddddd.rlib"),
                                    b"private",
                                )
                                .expect("private write");
                                assert_eq!(
                                    fs::read(donor.join("debug/deps/libplain-dddddddddddddddd.rlib"))
                                        .expect("donor preserved"),
                                    b"dependency"
                                );
                            assert!(workspace.path().join("lib.rs").exists());
                            assert!(control_root.join(format!("{name}.json")).exists());

                 }
                }

        proptest! {
                 #![proptest_config(Config::with_cases(7))]
                 #[test]
                 fn excludes_workspace_binary_for_each_generated_input(_case in CASE_1..CASE_2) {
                let fixture = excludes_workspace_binary_fixture();
                let root = fixture.root.clone();
                let donor = fixture.donor.clone();
                let worker = fixture.worker.clone();
                let plain = &fixture.plain;
                let workspace = &fixture.workspace;
                let consumer = &fixture.consumer;
                let control_root = fixture.control_root.clone();
                let name = fixture.name;

                let result = seed(
                                &donor,
                                &worker,
                                &root,
                                &[plain.path().to_path_buf(), consumer.path().to_path_buf()],
                            );

                                result.expect("independent dependency retained");
        assert_eq!(fs::read(worker.join("CACHEDIR.TAG")).expect("published target tag"), b"Signature: 8a477f597d28d172789f06886806bc55\n");
                                assert_eq!(
                                    fs::read(worker.join("debug/deps/libplain-dddddddddddddddd.rlib"))
                                        .expect("plain dependency"),
                                    b"dependency"
                                );
                                for artifact in ["workspace-cccccccccccccccc", "consumer-aaaaaaaaaaaaaaaa"] {
                                    assert_eq!(fs::symlink_metadata(worker
                                            .join(format!("debug/deps/lib{artifact}.rlib"))).expect_err("no published entry").kind(), ErrorKind::NotFound);
                                }
                                fs::write(
                                    worker.join("debug/deps/libplain-dddddddddddddddd.rlib"),
                                    b"private",
                                )
                                .expect("private write");
                                assert_eq!(
                                    fs::read(donor.join("debug/deps/libplain-dddddddddddddddd.rlib"))
                                        .expect("donor preserved"),
                                    b"dependency"
                                );
                            assert!(workspace.path().join("lib.rs").exists());
                            assert!(control_root.join(format!("{name}.json")).exists());

                 }
                }

        proptest! {
                 #![proptest_config(Config::with_cases(7))]
                 #[test]
                 fn excludes_workspace_test_binary_for_each_generated_input(_case in CASE_2..CASE_3) {
                let fixture = excludes_workspace_test_binary_fixture();
                let root = fixture.root.clone();
                let donor = fixture.donor.clone();
                let worker = fixture.worker.clone();
                let plain = &fixture.plain;
                let workspace = &fixture.workspace;
                let consumer = &fixture.consumer;
                let control_root = fixture.control_root.clone();
                let name = fixture.name;

                let result = seed(
                                &donor,
                                &worker,
                                &root,
                                &[plain.path().to_path_buf(), consumer.path().to_path_buf()],
                            );

                                result.expect("independent dependency retained");
        assert_eq!(fs::read(worker.join("CACHEDIR.TAG")).expect("published target tag"), b"Signature: 8a477f597d28d172789f06886806bc55\n");
                                assert_eq!(
                                    fs::read(worker.join("debug/deps/libplain-dddddddddddddddd.rlib"))
                                        .expect("plain dependency"),
                                    b"dependency"
                                );
                                for artifact in ["workspace-cccccccccccccccc", "consumer-aaaaaaaaaaaaaaaa"] {
                                    assert_eq!(fs::symlink_metadata(worker
                                            .join(format!("debug/deps/lib{artifact}.rlib"))).expect_err("no published entry").kind(), ErrorKind::NotFound);
                                }
                                fs::write(
                                    worker.join("debug/deps/libplain-dddddddddddddddd.rlib"),
                                    b"private",
                                )
                                .expect("private write");
                                assert_eq!(
                                    fs::read(donor.join("debug/deps/libplain-dddddddddddddddd.rlib"))
                                        .expect("donor preserved"),
                                    b"dependency"
                                );
                            assert!(workspace.path().join("lib.rs").exists());
                            assert!(control_root.join(format!("{name}.json")).exists());

                 }
                }

        proptest! {
                 #![proptest_config(Config::with_cases(7))]
                 #[test]
                 fn excludes_workspace_integration_test_for_each_generated_input(_case in CASE_3..CASE_4) {
                let fixture = excludes_workspace_integration_test_fixture();
                let root = fixture.root.clone();
                let donor = fixture.donor.clone();
                let worker = fixture.worker.clone();
                let plain = &fixture.plain;
                let workspace = &fixture.workspace;
                let consumer = &fixture.consumer;
                let control_root = fixture.control_root.clone();
                let name = fixture.name;

                let result = seed(
                                &donor,
                                &worker,
                                &root,
                                &[plain.path().to_path_buf(), consumer.path().to_path_buf()],
                            );

                                result.expect("independent dependency retained");
        assert_eq!(fs::read(worker.join("CACHEDIR.TAG")).expect("published target tag"), b"Signature: 8a477f597d28d172789f06886806bc55\n");
                                assert_eq!(
                                    fs::read(worker.join("debug/deps/libplain-dddddddddddddddd.rlib"))
                                        .expect("plain dependency"),
                                    b"dependency"
                                );
                                for artifact in ["workspace-cccccccccccccccc", "consumer-aaaaaaaaaaaaaaaa"] {
                                    assert_eq!(fs::symlink_metadata(worker
                                            .join(format!("debug/deps/lib{artifact}.rlib"))).expect_err("no published entry").kind(), ErrorKind::NotFound);
                                }
                                fs::write(
                                    worker.join("debug/deps/libplain-dddddddddddddddd.rlib"),
                                    b"private",
                                )
                                .expect("private write");
                                assert_eq!(
                                    fs::read(donor.join("debug/deps/libplain-dddddddddddddddd.rlib"))
                                        .expect("donor preserved"),
                                    b"dependency"
                                );
                            assert!(workspace.path().join("lib.rs").exists());
                            assert!(control_root.join(format!("{name}.json")).exists());

                 }
                }

        proptest! {
                 #![proptest_config(Config::with_cases(7))]
                 #[test]
                 fn excludes_workspace_example_for_each_generated_input(_case in CASE_4..CASE_5) {
                let fixture = excludes_workspace_example_fixture();
                let root = fixture.root.clone();
                let donor = fixture.donor.clone();
                let worker = fixture.worker.clone();
                let plain = &fixture.plain;
                let workspace = &fixture.workspace;
                let consumer = &fixture.consumer;
                let control_root = fixture.control_root.clone();
                let name = fixture.name;

                let result = seed(
                                &donor,
                                &worker,
                                &root,
                                &[plain.path().to_path_buf(), consumer.path().to_path_buf()],
                            );

                                result.expect("independent dependency retained");
        assert_eq!(fs::read(worker.join("CACHEDIR.TAG")).expect("published target tag"), b"Signature: 8a477f597d28d172789f06886806bc55\n");
                                assert_eq!(
                                    fs::read(worker.join("debug/deps/libplain-dddddddddddddddd.rlib"))
                                        .expect("plain dependency"),
                                    b"dependency"
                                );
                                for artifact in ["workspace-cccccccccccccccc", "consumer-aaaaaaaaaaaaaaaa"] {
                                    assert_eq!(fs::symlink_metadata(worker
                                            .join(format!("debug/deps/lib{artifact}.rlib"))).expect_err("no published entry").kind(), ErrorKind::NotFound);
                                }
                                fs::write(
                                    worker.join("debug/deps/libplain-dddddddddddddddd.rlib"),
                                    b"private",
                                )
                                .expect("private write");
                                assert_eq!(
                                    fs::read(donor.join("debug/deps/libplain-dddddddddddddddd.rlib"))
                                        .expect("donor preserved"),
                                    b"dependency"
                                );
                            assert!(workspace.path().join("lib.rs").exists());
                            assert!(control_root.join(format!("{name}.json")).exists());

                 }
                }

        proptest! {
         #![proptest_config(Config::with_cases(7))]
         #[test]
         fn refuses_unknown_workspace_target_for_each_generated_input(_case in CASE_5..CASE_6) {
        let fixture = refuses_unknown_workspace_target_fixture();
        let root = fixture.root.clone();
        let donor = fixture.donor.clone();
        let worker = fixture.worker.clone();
        let plain = &fixture.plain;
        let workspace = &fixture.workspace;
        let consumer = &fixture.consumer;
        let control_root = fixture.control_root.clone();
        let name = fixture.name;

        let result = seed(
                        &donor,
                        &worker,
                        &root,
                        &[plain.path().to_path_buf(), consumer.path().to_path_buf()],
                    );

                        assert_eq!(
                            result.expect_err("refused control").to_string(),
                            {
                                "unknown non-library unit control"
                            }
                        );
                        assert_eq!(fs::symlink_metadata(worker).expect_err("no published entry").kind(), ErrorKind::NotFound);
                    assert!(workspace.path().join("lib.rs").exists());
                    assert!(control_root.join(format!("{name}.json")).exists());

         }
        }

        proptest! {
         #![proptest_config(Config::with_cases(7))]
         #[test]
         fn refuses_ambiguous_workspace_target_for_each_generated_input(_case in CASE_6..CASE_7) {
        let fixture = refuses_ambiguous_workspace_target_fixture();
        let root = fixture.root.clone();
        let donor = fixture.donor.clone();
        let worker = fixture.worker.clone();
        let plain = &fixture.plain;
        let workspace = &fixture.workspace;
        let consumer = &fixture.consumer;
        let control_root = fixture.control_root.clone();
        let name = fixture.name;

        let result = seed(
                        &donor,
                        &worker,
                        &root,
                        &[plain.path().to_path_buf(), consumer.path().to_path_buf()],
                    );

                        assert_eq!(
                            result.expect_err("refused control").to_string(),
                            {
                                "ambiguous non-library unit control"
                            }
                        );
                        assert_eq!(fs::symlink_metadata(worker).expect_err("no published entry").kind(), ErrorKind::NotFound);
                    assert!(workspace.path().join("lib.rs").exists());
                    assert!(control_root.join(format!("{name}.json")).exists());

         }
        }

        proptest! {
         #[test]
         fn refuses_short_dependency_tuple_for_each_generated_input(_case in CASE_0..CASE_1) {
        let fixture = refuses_short_dependency_tuple_fixture();
        let root = fixture.root.clone();
        let donor = fixture.donor.clone();
        let destination = fixture.destination.clone();
        let origin = &fixture.origin;
        let consumer = &fixture.consumer;
        let fingerprint = fixture.fingerprint.clone();
        let expected = fixture.expected.clone();

        let result = seed(
                        &donor,
                        &destination,
                        &root,
                        &{
                            vec![origin.path().to_path_buf(), consumer.path().to_path_buf()]
                        },
                    );

                        result.expect_err("foreign input is refused");
                        assert_eq!(fs::symlink_metadata(destination).expect_err("no published entry").kind(), ErrorKind::NotFound);
                    assert_eq!(
                        fs::read(fingerprint.join("lib-consumer")).expect("unchanged identity"),
                        expected
                    );
                    assert_eq!(
                        fs::read(donor.join("debug/deps/libconsumer-aaaaaaaaaaaaaaaa.rlib"))
                            .expect("unchanged donor"),
                        b"dependency"
                    );

         }
        }

        proptest! {
         #[test]
         fn refuses_nonnumeric_dependency_reference_for_each_generated_input(_case in CASE_1..CASE_2) {
        let fixture = refuses_nonnumeric_dependency_reference_fixture();
        let root = fixture.root.clone();
        let donor = fixture.donor.clone();
        let destination = fixture.destination.clone();
        let origin = &fixture.origin;
        let consumer = &fixture.consumer;
        let fingerprint = fixture.fingerprint.clone();
        let expected = fixture.expected.clone();

        let result = seed(
                        &donor,
                        &destination,
                        &root,
                        &{
                            vec![origin.path().to_path_buf(), consumer.path().to_path_buf()]
                        },
                    );

                        result.expect_err("foreign input is refused");
                        assert_eq!(fs::symlink_metadata(destination).expect_err("no published entry").kind(), ErrorKind::NotFound);
                    assert_eq!(
                        fs::read(fingerprint.join("lib-consumer")).expect("unchanged identity"),
                        expected
                    );
                    assert_eq!(
                        fs::read(donor.join("debug/deps/libconsumer-aaaaaaaaaaaaaaaa.rlib"))
                            .expect("unchanged donor"),
                        b"dependency"
                    );

         }
        }

        proptest! {
         #[test]
         fn refuses_invalid_unit_identity_for_each_generated_input(_case in CASE_2..CASE_3) {
        let fixture = refuses_invalid_unit_identity_fixture();
        let root = fixture.root.clone();
        let donor = fixture.donor.clone();
        let destination = fixture.destination.clone();
        let origin = &fixture.origin;
        let consumer = &fixture.consumer;
        let fingerprint = fixture.fingerprint.clone();
        let expected = fixture.expected.clone();

        let result = seed(
                        &donor,
                        &destination,
                        &root,
                        &{
                            vec![origin.path().to_path_buf(), consumer.path().to_path_buf()]
                        },
                    );

                        result.expect_err("foreign input is refused");
                        assert_eq!(fs::symlink_metadata(destination).expect_err("no published entry").kind(), ErrorKind::NotFound);
                    assert_eq!(
                        fs::read(fingerprint.join("lib-consumer")).expect("unchanged identity"),
                        expected
                    );
                    assert_eq!(
                        fs::read(donor.join("debug/deps/libconsumer-aaaaaaaaaaaaaaaa.rlib"))
                            .expect("unchanged donor"),
                        b"dependency"
                    );

         }
        }

        proptest! {
         #[test]
         fn refuses_macro_identity_alias_for_each_generated_input(_case in CASE_4..CASE_5) {
        let fixture = refuses_macro_identity_alias_fixture();
        let root = fixture.root.clone();
        let donor = fixture.donor.clone();
        let destination = fixture.destination.clone();
        let origin = &fixture.origin;
        let consumer = &fixture.consumer;
        let fingerprint = fixture.fingerprint.clone();
        let expected = fixture.expected.clone();

        let result = seed(
                        &donor,
                        &destination,
                        &root,
                        &{
                            vec![origin.path().to_path_buf(), consumer.path().to_path_buf()]
                        },
                    );

                        result.expect_err("foreign input is refused");
                        assert_eq!(fs::symlink_metadata(destination).expect_err("no published entry").kind(), ErrorKind::NotFound);
                    assert_eq!(
                        fs::read(fingerprint.join("lib-consumer")).expect("unchanged identity"),
                        expected
                    );
                    assert_eq!(
                        fs::read(donor.join("debug/deps/libconsumer-aaaaaaaaaaaaaaaa.rlib"))
                            .expect("unchanged donor"),
                        b"dependency"
                    );

         }
        }

        proptest! {
         #[test]
         fn refuses_mutable_identity_alias_for_each_generated_input(_case in CASE_5..CASE_6) {
        let fixture = refuses_mutable_identity_alias_fixture();
        let root = fixture.root.clone();
        let donor = fixture.donor.clone();
        let destination = fixture.destination.clone();
        let consumer = &fixture.consumer;
        let fingerprint = fixture.fingerprint.clone();
        let expected = fixture.expected.clone();

        let result = seed(
                        &donor,
                        &destination,
                        &root,
                        &{
                            vec![consumer.path().to_path_buf()]
                        },
                    );

                        result.expect_err("foreign input is refused");
                        assert_eq!(fs::symlink_metadata(destination).expect_err("no published entry").kind(), ErrorKind::NotFound);
                    assert_eq!(
                        fs::read(fingerprint.join("lib-consumer")).expect("unchanged identity"),
                        expected
                    );
                    assert_eq!(
                        fs::read(donor.join("debug/deps/libconsumer-aaaaaaaaaaaaaaaa.rlib"))
                            .expect("unchanged donor"),
                        b"dependency"
                    );

         }
        }

        proptest! {
         #[test]
         fn refuses_partial_mutable_library_alias_for_each_generated_input(_case in CASE_6..CASE_7) {
        let fixture = refuses_partial_mutable_library_alias_fixture();
        let root = fixture.root.clone();
        let donor = fixture.donor.clone();
        let destination = fixture.destination.clone();
        let consumer = &fixture.consumer;
        let fingerprint = fixture.fingerprint.clone();
        let expected = fixture.expected.clone();

        let result = seed(
                        &donor,
                        &destination,
                        &root,
                        &{
                            vec![consumer.path().to_path_buf()]
                        },
                    );

                        result.expect_err("foreign input is refused");
                        assert_eq!(fs::symlink_metadata(destination).expect_err("no published entry").kind(), ErrorKind::NotFound);
                    assert_eq!(
                        fs::read(fingerprint.join("lib-consumer")).expect("unchanged identity"),
                        expected
                    );
                    assert_eq!(
                        fs::read(donor.join("debug/deps/libconsumer-aaaaaaaaaaaaaaaa.rlib"))
                            .expect("unchanged donor"),
                        b"dependency"
                    );

         }
        }

        proptest! {
         #[test]
         fn refuses_workspace_test_identity_alias_for_each_generated_input(_case in CASE_7..CASE_8) {
        let fixture = refuses_workspace_test_identity_alias_fixture();
        let root = fixture.root.clone();
        let donor = fixture.donor.clone();
        let destination = fixture.destination.clone();
        let consumer = &fixture.consumer;
        let fingerprint = fixture.fingerprint.clone();
        let expected = fixture.expected.clone();

        let result = seed(
                        &donor,
                        &destination,
                        &root,
                        &{
                            vec![consumer.path().to_path_buf()]
                        },
                    );

                        result.expect_err("foreign input is refused");
                        assert_eq!(fs::symlink_metadata(destination).expect_err("no published entry").kind(), ErrorKind::NotFound);
                    assert_eq!(
                        fs::read(fingerprint.join("lib-consumer")).expect("unchanged identity"),
                        expected
                    );
                    assert_eq!(
                        fs::read(donor.join("debug/deps/libconsumer-aaaaaaaaaaaaaaaa.rlib"))
                            .expect("unchanged donor"),
                        b"dependency"
                    );

         }
        }

        proptest! {
         #[test]
         fn copies_immutable_dependency_closure_for_each_generated_input(_origin_immutable in prop::sample::select(vec![true]), _dynamic in prop::sample::select(vec![false])) {
        let fixture = copies_immutable_dependency_closure_fixture();
        let root = fixture.root.clone();
        let donor = fixture.donor.clone();
        let destination = fixture.destination.clone();
        let immutable = fixture.immutable;

        seed(&donor, &destination, &root, &immutable).expect("safe closure");
                    for (name, hash) in [
                        ("origin", "cccccccccccccccc"),
                        ("middle", "bbbbbbbbbbbbbbbb"),
                        ("indirect", "aaaaaaaaaaaaaaaa"),
                    ] {
                        let library = format!("debug/deps/lib{name}-{hash}.rlib");
                        assert!(
                            destination.join(library).exists()
                        );
                    }
                    assert_eq!(fs::symlink_metadata(destination
                            .join("debug/deps/libmissing-eeeeeeeeeeeeeeee.rlib")).expect_err("no published entry").kind(), ErrorKind::NotFound);
                    let plain_library = "debug/deps/libplain-dddddddddddddddd.rlib";
                    assert_eq!(
                        fs::read(destination.join(plain_library)).expect("retained independent leaf"),
                        b"dependency"
                    );
                    fs::write(destination.join(plain_library), b"private").expect("private write");
                    assert_eq!(
                        fs::read(donor.join(plain_library)).expect("unchanged donor"),
                        b"dependency"
                    );

         }
        }

        proptest! {
         #[test]
         fn prunes_mutable_dependency_closure_for_each_generated_input(_origin_immutable in prop::sample::select(vec![false]), _dynamic in prop::sample::select(vec![false])) {
        let fixture = prunes_mutable_dependency_closure_fixture();
        let root = fixture.root.clone();
        let donor = fixture.donor.clone();
        let destination = fixture.destination.clone();
        let immutable = fixture.immutable;

        seed(&donor, &destination, &root, &immutable).expect("safe closure");
                    for (name, hash) in [
                        ("origin", "cccccccccccccccc"),
                        ("middle", "bbbbbbbbbbbbbbbb"),
                        ("indirect", "aaaaaaaaaaaaaaaa"),
                    ] {
                        let library = format!("debug/deps/lib{name}-{hash}.rlib");
                        assert!(
                            !destination.join(library).exists()
                        );
                    }
                    assert_eq!(fs::symlink_metadata(destination
                            .join("debug/deps/libmissing-eeeeeeeeeeeeeeee.rlib")).expect_err("no published entry").kind(), ErrorKind::NotFound);
                    let plain_library = "debug/deps/libplain-dddddddddddddddd.rlib";
                    assert_eq!(
                        fs::read(destination.join(plain_library)).expect("retained independent leaf"),
                        b"dependency"
                    );
                    fs::write(destination.join(plain_library), b"private").expect("private write");
                    assert_eq!(
                        fs::read(donor.join(plain_library)).expect("unchanged donor"),
                        b"dependency"
                    );

         }
        }

        proptest! {
         #[test]
         fn prunes_macro_dependency_closure_for_each_generated_input(_origin_immutable in prop::sample::select(vec![true]), _dynamic in prop::sample::select(vec![true])) {
        let fixture = prunes_macro_dependency_closure_fixture();
        let root = fixture.root.clone();
        let donor = fixture.donor.clone();
        let destination = fixture.destination.clone();
        let immutable = fixture.immutable;

        seed(&donor, &destination, &root, &immutable).expect("safe closure");
                    for (name, hash) in [
                        ("origin", "cccccccccccccccc"),
                        ("middle", "bbbbbbbbbbbbbbbb"),
                        ("indirect", "aaaaaaaaaaaaaaaa"),
                    ] {
                        let library = format!("debug/deps/lib{name}-{hash}.rlib");
                        assert!(
                            !destination.join(library).exists()
                        );
                    }
                    assert_eq!(fs::symlink_metadata(destination
                            .join("debug/deps/libmissing-eeeeeeeeeeeeeeee.rlib")).expect_err("no published entry").kind(), ErrorKind::NotFound);
                    let plain_library = "debug/deps/libplain-dddddddddddddddd.rlib";
                    assert_eq!(
                        fs::read(destination.join(plain_library)).expect("retained independent leaf"),
                        b"dependency"
                    );
                    fs::write(destination.join(plain_library), b"private").expect("private write");
                    assert_eq!(
                        fs::read(donor.join(plain_library)).expect("unchanged donor"),
                        b"dependency"
                    );

         }
        }

        proptest! {
         #[test]
         fn prunes_mutable_macro_dependency_closure_for_each_generated_input(_origin_immutable in prop::sample::select(vec![false]), _dynamic in prop::sample::select(vec![true])) {
        let fixture = prunes_mutable_macro_dependency_closure_fixture();
        let root = fixture.root.clone();
        let donor = fixture.donor.clone();
        let destination = fixture.destination.clone();
        let immutable = fixture.immutable;

        seed(&donor, &destination, &root, &immutable).expect("safe closure");
                    for (name, hash) in [
                        ("origin", "cccccccccccccccc"),
                        ("middle", "bbbbbbbbbbbbbbbb"),
                        ("indirect", "aaaaaaaaaaaaaaaa"),
                    ] {
                        let library = format!("debug/deps/lib{name}-{hash}.rlib");
                        assert!(
                            !destination.join(library).exists()
                        );
                    }
                    assert_eq!(fs::symlink_metadata(destination
                            .join("debug/deps/libmissing-eeeeeeeeeeeeeeee.rlib")).expect_err("no published entry").kind(), ErrorKind::NotFound);
                    let plain_library = "debug/deps/libplain-dddddddddddddddd.rlib";
                    assert_eq!(
                        fs::read(destination.join(plain_library)).expect("retained independent leaf"),
                        b"dependency"
                    );
                    fs::write(destination.join(plain_library), b"private").expect("private write");
                    assert_eq!(
                        fs::read(donor.join(plain_library)).expect("unchanged donor"),
                        b"dependency"
                    );

         }
        }

        proptest! {
         #[test]
         fn refuses_unknown_immutable_non_library_for_each_payload(bytes in prop::collection::vec(any::<u8>(), 0..80)) {
        let fixture = unknown_non_library_fixture(&bytes);
        let allowed = [fixture.fixture.source.path().to_path_buf(),fixture.independent.path().to_path_buf()];

        let result = seed(&fixture.fixture.donor, &fixture.fixture.worker, fixture.fixture.owned.path(), &allowed);

        let error = result.expect_err("missing immutable library control is refused");
        assert_eq!(error.kind(), ErrorKind::NotFound);
        assert_eq!(fs::symlink_metadata(&fixture.fixture.worker).expect_err("worker absent").kind(), ErrorKind::NotFound);
        assert_eq!(fs::read(fixture.fixture.donor.join("debug/deps/libindependent-000000000000abcf.rlib")).expect("independent donor"), b"dependency");
        assert_eq!(fs::read(fixture.fixture.donor.join("debug/deps/libdependency-000000000000abcd.rlib")).expect("primary donor"), bytes);

         }
        }

        #[cfg(unix)]
        proptest! {
                 #[test]
                 fn admits_logical_ancestor_alias_for_each_generated_input(_case in CASE_0..CASE_1) {
                let fixture = admits_logical_ancestor_alias_fixture();
                let donor = fixture.donor.clone();
                let workspace = fixture.workspace.clone();
                let destination = fixture.destination.clone();
                let allowed = fixture.allowed;

                let result = seed(&donor, &destination, &workspace, &allowed);
                            let library = "debug/deps/liborigin-cccccccccccccccc.rlib";

                                result.expect("safe alias roots");
        assert_eq!(fs::read(destination.join("CACHEDIR.TAG")).expect("published target tag"), b"Signature: 8a477f597d28d172789f06886806bc55\n");
                                assert_eq!(
                                    fs::read(destination.join(library)).expect("private library"),
                                    b"dependency"
                                );
                                fs::write(destination.join(library), b"private").expect("private write");
                            assert_eq!(
                                fs::read(donor.join(library)).expect("unchanged donor"),
                                b"dependency"
                            );

                 }
                }

        #[cfg(unix)]
        proptest! {
         #[test]
         fn refuses_canonical_donor_overlap_for_each_generated_input(_case in CASE_1..CASE_2) {
        let fixture = refuses_canonical_donor_overlap_fixture();
        let donor = fixture.donor.clone();
        let workspace = fixture.workspace.clone();
        let destination = fixture.destination.clone();
        let allowed = fixture.allowed;

        let result = seed(&donor, &destination, &workspace, &allowed);
                    let library = "debug/deps/liborigin-cccccccccccccccc.rlib";

                        result.expect_err("foreign input is refused");
                        assert_eq!(fs::symlink_metadata(destination).expect_err("no published entry").kind(), ErrorKind::NotFound);
                    assert_eq!(
                        fs::read(donor.join(library)).expect("unchanged donor"),
                        b"dependency"
                    );

         }
        }

        #[cfg(unix)]
        proptest! {
         #[test]
         fn refuses_allowlisted_workspace_source_for_each_generated_input(_case in CASE_2..CASE_3) {
        let fixture = refuses_allowlisted_workspace_source_fixture();
        let donor = fixture.donor.clone();
        let workspace = fixture.workspace.clone();
        let destination = fixture.destination.clone();
        let allowed = fixture.allowed;

        let result = seed(&donor, &destination, &workspace, &allowed);
                    let library = "debug/deps/liborigin-cccccccccccccccc.rlib";

                        result.expect_err("foreign input is refused");
                        assert_eq!(fs::symlink_metadata(destination).expect_err("no published entry").kind(), ErrorKind::NotFound);
                    assert_eq!(
                        fs::read(donor.join(library)).expect("unchanged donor"),
                        b"dependency"
                    );

         }
        }

        #[cfg(unix)]
        proptest! {
                 #[test]
                 fn admits_canonical_producer_spelling_for_each_generated_input(_case in CASE_3..CASE_4) {
                let fixture = admits_canonical_producer_spelling_fixture();
                let donor = fixture.donor.clone();
                let workspace = fixture.workspace.clone();
                let destination = fixture.destination.clone();
                let allowed = fixture.allowed;

                let result = seed(&donor, &destination, &workspace, &allowed);
                            let library = "debug/deps/liborigin-cccccccccccccccc.rlib";

                                result.expect("safe alias roots");
        assert_eq!(fs::read(destination.join("CACHEDIR.TAG")).expect("published target tag"), b"Signature: 8a477f597d28d172789f06886806bc55\n");
                                assert_eq!(
                                    fs::read(destination.join(library)).expect("private library"),
                                    b"dependency"
                                );
                                fs::write(destination.join(library), b"private").expect("private write");
                            assert_eq!(
                                fs::read(donor.join(library)).expect("unchanged donor"),
                                b"dependency"
                            );

                 }
                }

        proptest! {
                 #[test]
                 fn copies_stable_environment_records_for_each_generated_input(_case in CASE_0..CASE_1) {
                let fixture = copies_stable_environment_records_fixture();
                let root = fixture.root.clone();
                let donor = fixture.donor.clone();
                let destination = fixture.destination.clone();
                let origin = &fixture.origin;
                let depinfo = fixture.depinfo.clone();
                let document = fixture.document.clone();

                let result = seed(&donor, &destination, &root, &[origin.path().to_path_buf()]);
                            let library = "debug/deps/liborigin-cccccccccccccccc.rlib";

                                result.expect("relocatable environment controls");
        assert_eq!(fs::read(destination.join("CACHEDIR.TAG")).expect("published target tag"), b"Signature: 8a477f597d28d172789f06886806bc55\n");
                                assert_eq!(
                                    fs::read(destination.join(library)).expect("retained library"),
                                    b"dependency"
                                );
                                assert_eq!(
                                    fs::read_to_string(destination.join("debug/deps/origin-cccccccccccccccc.d"))
                                        .expect("copied exact controls"),
                                    document
                                );
                            assert_eq!(
                                fs::read_to_string(&depinfo).expect("unchanged donor controls"),
                                document
                            );
                            assert_eq!(
                                fs::read(donor.join(library)).expect("unchanged donor"),
                                b"dependency"
                            );

                 }
                }

        proptest! {
         #[test]
         fn refuses_logical_donor_environment_for_each_generated_input(_case in CASE_1..CASE_2) {
        let fixture = refuses_logical_donor_environment_fixture();
        let root = fixture.root.clone();
        let donor = fixture.donor.clone();
        let destination = fixture.destination.clone();
        let origin = &fixture.origin;
        let depinfo = fixture.depinfo.clone();
        let document = fixture.document.clone();

        let result = seed(&donor, &destination, &root, &[origin.path().to_path_buf()]);
                    let library = "debug/deps/liborigin-cccccccccccccccc.rlib";

                        result.expect_err("foreign input is refused");
                        assert_eq!(fs::symlink_metadata(destination).expect_err("no published entry").kind(), ErrorKind::NotFound);
                    assert_eq!(
                        fs::read_to_string(&depinfo).expect("unchanged donor controls"),
                        document
                    );
                    assert_eq!(
                        fs::read(donor.join(library)).expect("unchanged donor"),
                        b"dependency"
                    );

         }
        }

        proptest! {
         #[test]
         fn refuses_canonical_donor_environment_for_each_generated_input(_case in CASE_2..CASE_3) {
        let fixture = refuses_canonical_donor_environment_fixture();
        let root = fixture.root.clone();
        let donor = fixture.donor.clone();
        let destination = fixture.destination.clone();
        let origin = &fixture.origin;
        let depinfo = fixture.depinfo.clone();
        let document = fixture.document.clone();

        let result = seed(&donor, &destination, &root, &[origin.path().to_path_buf()]);
                    let library = "debug/deps/liborigin-cccccccccccccccc.rlib";

                        result.expect_err("foreign input is refused");
                        assert_eq!(fs::symlink_metadata(destination).expect_err("no published entry").kind(), ErrorKind::NotFound);
                    assert_eq!(
                        fs::read_to_string(&depinfo).expect("unchanged donor controls"),
                        document
                    );
                    assert_eq!(
                        fs::read(donor.join(library)).expect("unchanged donor"),
                        b"dependency"
                    );

         }
        }

        proptest! {
                 #[test]
                 fn admits_immutable_identity_aliases_for_each_generated_input(_case in CASE_3..CASE_4) {
                let fixture = admits_immutable_identity_aliases_fixture();
                let root = fixture.root.clone();
                let donor = fixture.donor.clone();
                let destination = fixture.destination.clone();
                let origin = &fixture.origin;
                let consumer = &fixture.consumer;
                let fingerprint = fixture.fingerprint.clone();
                let expected = fixture.expected.clone();

                let result = seed(
                                &donor,
                                &destination,
                                &root,
                                &{
                                    vec![origin.path().to_path_buf(), consumer.path().to_path_buf()]
                                },
                            );
                            {
                                result.expect("immutable identity aliases");
        assert_eq!(fs::read(destination.join("CACHEDIR.TAG")).expect("published target tag"), b"Signature: 8a477f597d28d172789f06886806bc55\n");
                                for library in [
                                    "liborigin-cccccccccccccccc.rlib",
                                    "libconsumer-aaaaaaaaaaaaaaaa.rlib",
                                ] {
                                    assert_eq!(
                                        fs::read(destination.join("debug/deps").join(library))
                                            .expect("retained immutable aliases"),
                                        b"dependency"
                                    );
                                }
                            }
                            assert_eq!(
                                fs::read(fingerprint.join("lib-consumer")).expect("unchanged identity"),
                                expected
                            );
                            assert_eq!(
                                fs::read(donor.join("debug/deps/libconsumer-aaaaaaaaaaaaaaaa.rlib"))
                                    .expect("unchanged donor"),
                                b"dependency"
                            );

                 }
                }

        proptest! {
         #[test]
         fn copies_release_profile_for_each_layout(_layout in prop::sample::select(vec!["release"])) {
        let fixture = copies_release_profile_fixture();
        let root = fixture.root.clone();
        let donor = fixture.donor.clone();
        let destination = fixture.destination.clone();
        let origin = &fixture.origin;
        let generated = &fixture.generated;

        seed(
                        &donor,
                        &destination,
                        &root,
                        &[origin.path().to_path_buf(), generated.path().to_path_buf()],
                    )
                    .expect("nested profile");
                    let library = PathBuf::from("release").join("deps/liborigin-cccccccccccccccc.rlib");
                    assert_eq!(
                        fs::read(destination.join(&library)).expect("retained library"),
                        b"dependency"
                    );
                    assert_eq!(fs::symlink_metadata(destination.join("build")).expect_err("no published entry").kind(), ErrorKind::NotFound);

                    fs::write(destination.join(&library), b"private").expect("private write");
                    assert_eq!(
                        fs::read(donor.join(&library)).expect("unchanged donor"),
                        b"dependency"
                    );

         }
        }

        proptest! {
         #[test]
         fn copies_custom_profile_for_each_layout(_layout in prop::sample::select(vec!["custom-profile"])) {
        let fixture = copies_custom_profile_fixture();
        let root = fixture.root.clone();
        let donor = fixture.donor.clone();
        let destination = fixture.destination.clone();
        let origin = &fixture.origin;
        let generated = &fixture.generated;

        seed(
                        &donor,
                        &destination,
                        &root,
                        &[origin.path().to_path_buf(), generated.path().to_path_buf()],
                    )
                    .expect("nested profile");
                    let library = PathBuf::from("custom-profile").join("deps/liborigin-cccccccccccccccc.rlib");
                    assert_eq!(
                        fs::read(destination.join(&library)).expect("retained library"),
                        b"dependency"
                    );
                    assert_eq!(fs::symlink_metadata(destination.join("build")).expect_err("no published entry").kind(), ErrorKind::NotFound);

                    fs::write(destination.join(&library), b"private").expect("private write");
                    assert_eq!(
                        fs::read(donor.join(&library)).expect("unchanged donor"),
                        b"dependency"
                    );

         }
        }

        proptest! {
         #[test]
         fn copies_llvm_cov_nested_profile_for_each_layout(_layout in prop::sample::select(vec!["llvm-cov-target/debug"])) {
        let fixture = copies_llvm_cov_nested_profile_fixture();
        let root = fixture.root.clone();
        let donor = fixture.donor.clone();
        let destination = fixture.destination.clone();
        let origin = &fixture.origin;
        let generated = &fixture.generated;

        seed(
                        &donor,
                        &destination,
                        &root,
                        &[origin.path().to_path_buf(), generated.path().to_path_buf()],
                    )
                    .expect("nested profile");
                    let library = PathBuf::from("llvm-cov-target/debug").join("deps/liborigin-cccccccccccccccc.rlib");
                    assert_eq!(
                        fs::read(destination.join(&library)).expect("retained library"),
                        b"dependency"
                    );
                    assert_eq!(fs::symlink_metadata(destination.join("build")).expect_err("no published entry").kind(), ErrorKind::NotFound);

                        assert_eq!(
                            fs::read(destination.join("llvm-cov-target/CACHEDIR.TAG"))
                                .expect("nested Cargo tag"),
                            b"Signature: 8a477f597d28d172789f06886806bc55\n"
                        );

                    fs::write(destination.join(&library), b"private").expect("private write");
                    assert_eq!(
                        fs::read(donor.join(&library)).expect("unchanged donor"),
                        b"dependency"
                    );

         }
        }

        proptest! {
         #[test]
         fn copies_recursive_nested_profile_for_each_layout(_layout in prop::sample::select(vec!["nested/target/debug"])) {
        let fixture = copies_recursive_nested_profile_fixture();
        let root = fixture.root.clone();
        let donor = fixture.donor.clone();
        let destination = fixture.destination.clone();
        let origin = &fixture.origin;
        let generated = &fixture.generated;

        seed(
                        &donor,
                        &destination,
                        &root,
                        &[origin.path().to_path_buf(), generated.path().to_path_buf()],
                    )
                    .expect("nested profile");
                    let library = PathBuf::from("nested/target/debug").join("deps/liborigin-cccccccccccccccc.rlib");
                    assert_eq!(
                        fs::read(destination.join(&library)).expect("retained library"),
                        b"dependency"
                    );
                    assert_eq!(fs::symlink_metadata(destination.join("build")).expect_err("no published entry").kind(), ErrorKind::NotFound);

                    fs::write(destination.join(&library), b"private").expect("private write");
                    assert_eq!(
                        fs::read(donor.join(&library)).expect("unchanged donor"),
                        b"dependency"
                    );

         }
        }

        proptest! {
                 #![proptest_config(Config::with_cases(4))]
                 #[test]
                 fn copies_bound_modern_dependency_for_each_generated_input(_case in CASE_0..CASE_1) {
                let fixture = copies_bound_modern_dependency_fixture();
                let root = fixture.root.clone();
                let donor = fixture.donor.clone();
                let destination = fixture.destination.clone();
                let immutable = fixture.immutable;

                let result = seed(&donor, &destination, &root, &immutable);
                            {
                                result.expect("bound modern dependency");
        assert_eq!(fs::read(destination.join("CACHEDIR.TAG")).expect("published target tag"), b"Signature: 8a477f597d28d172789f06886806bc55\n");
                                let library =
                                    "debug/build/package/000000000000abcd/out/libdependency-000000000000abcd.rlib";
                                assert_eq!(
                                    fs::read(destination.join(library)).expect("private library"),
                                    b"dependency"
                                );
                                fs::write(destination.join(library), b"private").expect("private write");
                                assert_eq!(
                                    fs::read(donor.join(library)).expect("preserved donor"),
                                    b"dependency"
                                );
                            }

                 }
                }

        proptest! {
         #![proptest_config(Config::with_cases(4))]
         #[test]
         fn refuses_modern_enclosing_hash_mismatch_for_each_generated_input(_case in CASE_1..CASE_2) {
        let fixture = refuses_modern_enclosing_hash_mismatch_fixture();
        let root = fixture.root.clone();
        let donor = fixture.donor.clone();
        let destination = fixture.destination.clone();
        let immutable = fixture.immutable;

        let result = seed(&donor, &destination, &root, &immutable);
                    {
                        result.expect_err("foreign input is refused");
                        assert_eq!(fs::symlink_metadata(destination).expect_err("no published entry").kind(), ErrorKind::NotFound);
                    }

         }
        }

        proptest! {
         #![proptest_config(Config::with_cases(4))]
         #[test]
         fn refuses_modern_nonlibrary_control_for_each_generated_input(_case in CASE_2..CASE_3) {
        let fixture = refuses_modern_nonlibrary_control_fixture();
        let root = fixture.root.clone();
        let donor = fixture.donor.clone();
        let destination = fixture.destination.clone();
        let immutable = fixture.immutable;

        let result = seed(&donor, &destination, &root, &immutable);
                    {
                        result.expect_err("foreign input is refused");
                        assert_eq!(fs::symlink_metadata(destination).expect_err("no published entry").kind(), ErrorKind::NotFound);
                    }

         }
        }

        proptest! {
         #![proptest_config(Config::with_cases(4))]
         #[test]
         fn refuses_modern_non_directory_control_for_each_generated_input(_case in CASE_3..CASE_4) {
        let fixture = refuses_modern_non_directory_control_fixture();
        let root = fixture.root.clone();
        let donor = fixture.donor.clone();
        let destination = fixture.destination.clone();
        let immutable = fixture.immutable;

        let result = seed(&donor, &destination, &root, &immutable);
                    {
                        result.expect_err("foreign input is refused");
                        assert_eq!(fs::symlink_metadata(destination).expect_err("no published entry").kind(), ErrorKind::NotFound);
                    }

         }
        }

        proptest! {
         #![proptest_config(Config::with_cases(4))]
         #[test]
         fn refuses_mixed_partial_modern_library_for_each_generated_input(_case in CASE_4..CASE_5) {
        let fixture = refuses_mixed_partial_modern_library_fixture();
        let root = fixture.root.clone();
        let donor = fixture.donor.clone();
        let destination = fixture.destination.clone();
        let immutable = fixture.immutable;

        let result = seed(&donor, &destination, &root, &immutable);
                    {
                        result.expect_err("foreign input is refused");
                        assert_eq!(fs::symlink_metadata(destination).expect_err("no published entry").kind(), ErrorKind::NotFound);
                    }

         }
        }

        proptest! {
         #[test]
         fn refuses_modern_workspace_test_identity_alias_for_each_generated_input(_case in CASE_8..CASE_9) {
        let fixture = refuses_modern_workspace_test_identity_alias_fixture();
        let root = fixture.root.clone();
        let donor = fixture.donor.clone();
        let destination = fixture.destination.clone();
        let consumer = &fixture.consumer;
        let fingerprint = fixture.fingerprint.clone();
        let expected = fixture.expected.clone();

        let result = seed(
                        &donor,
                        &destination,
                        &root,
                        &{
                            vec![consumer.path().to_path_buf()]
                        },
                    );

                        result.expect_err("foreign input is refused");
                        assert_eq!(fs::symlink_metadata(destination).expect_err("no published entry").kind(), ErrorKind::NotFound);
                    assert_eq!(
                        fs::read(fingerprint.join("lib-consumer")).expect("unchanged identity"),
                        expected
                    );
                    assert_eq!(
                        fs::read(donor.join("debug/deps/libconsumer-aaaaaaaaaaaaaaaa.rlib"))
                            .expect("unchanged donor"),
                        b"dependency"
                    );

         }
        }

        proptest! {
                 #![proptest_config(Config::with_cases(4))]
                 #[test]
                 fn copies_relocated_library_for_each_payload(bytes in prop::collection::vec(any::<u8>(), 0..80)) {
                let fixture = relocated_fixture(&bytes);
                let immutable = [fixture.source.path().to_path_buf()];
                let artifact = "debug/deps/libdependency-000000000000abcd.rlib";

                let result = seed(&fixture.first, &fixture.second, &fixture.root, &immutable);

                result.expect("relocated copy");
        assert_eq!(fs::read(fixture.second.join("CACHEDIR.TAG")).expect("published target tag"), b"Signature: 8a477f597d28d172789f06886806bc55\n");
                assert_eq!(fs::read(fixture.second.join(artifact)).expect("second payload"), bytes);
                fs::write(fixture.second.join(artifact), b"private write").expect("private write");
                assert_eq!(fs::read(fixture.first.join(artifact)).expect("first unchanged"), bytes);
                assert_eq!(fs::symlink_metadata(fixture.root.join("donor")).expect_err("original reaped").kind(), ErrorKind::NotFound);
                 }
                }

        proptest! {
         #![proptest_config(Config::with_cases(4))]
         #[test]
         fn refuses_foreign_relocated_producer_for_each_payload(bytes in prop::collection::vec(any::<u8>(), 0..80)) {
        let fixture = foreign_producer_fixture(&bytes);
        let immutable = [fixture.source.path().to_path_buf()];
        let artifact = "debug/deps/libdependency-000000000000abcd.rlib";

        let result = seed(&fixture.first, &fixture.second, &fixture.root, &immutable);

        assert_eq!(result.expect_err("foreign producer").to_string(), "unsupported leaf producer");
        assert_eq!(fs::symlink_metadata(&fixture.second).expect_err("second absent").kind(), ErrorKind::NotFound);
        assert_eq!(fs::read(fixture.first.join(artifact)).expect("first unchanged"), bytes);
        assert_eq!(fs::symlink_metadata(fixture.root.join("donor")).expect_err("original reaped").kind(), ErrorKind::NotFound);
         }
        }
    }
}
