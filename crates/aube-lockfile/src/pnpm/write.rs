use super::dep_path::{
    dep_path_tail, parse_dep_path, peerless_dep_path, rewrite_peer_suffix, version_to_dep_path,
};
use super::format::reformat_for_pnpm_parity;
use crate::{DepType, Error, LocalSource, LockfileGraph};
use aube_manifest::PackageJson;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Component;
use std::path::Path;

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn hex_sha256(content: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(content);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Resolve the pnpm lockfile's selector -> patch-content SHA-256 map.
/// Parsed pnpm v10/v11 graphs already carry hashes. Fresh resolutions
/// carry manifest paths, which pnpm hashes after normalizing CRLF to LF.
fn pnpm_patch_hashes(
    lockfile_path: &Path,
    patched_dependencies: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, Error> {
    let root = lockfile_path.parent().unwrap_or_else(|| Path::new("."));
    patched_dependencies
        .iter()
        .map(|(selector, value)| {
            if is_sha256_hex(value) {
                return Ok((selector.clone(), value.to_ascii_lowercase()));
            }
            let rel = Path::new(value);
            if rel.is_absolute()
                || rel.has_root()
                || value.len() >= 2 && value.as_bytes()[1] == b':'
                || !rel
                    .components()
                    .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
            {
                return Err(Error::parse(
                    lockfile_path,
                    format!("unsafe patchedDependencies path for {selector}: {value:?}"),
                ));
            }
            let patch_path = root.join(rel);
            let content = std::fs::read_to_string(&patch_path)
                .map_err(|e| Error::Io(patch_path.clone(), e))?;
            let normalized = content.replace("\r\n", "\n");
            let hash = hex_sha256(normalized.as_bytes());
            Ok((selector.clone(), hash))
        })
        .collect()
}

fn strip_patch_hash_suffix(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut depth = 0usize;
    let mut copied = 0;
    let mut i = 0;
    let bytes = value.as_bytes();
    while i < bytes.len() {
        if bytes[i] == b'('
            && depth == 0
            && value[i..].starts_with("(patch_hash=")
            && let Some(end) = value[i..].find(')')
        {
            out.push_str(&value[copied..i]);
            i += end + 1;
            copied = i;
            continue;
        }
        match bytes[i] {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            _ => {}
        }
        i += 1;
    }
    out.push_str(&value[copied..]);
    out
}

/// pnpm places the patch identity before any peer-context suffix:
/// `1.0.0(patch_hash=<sha256>)(react@19.0.0)`.
fn with_patch_hash(value: &str, hash: Option<&str>) -> String {
    let bare = strip_patch_hash_suffix(value);
    let Some(hash) = hash else {
        return bare;
    };
    let suffix_at = bare.find('(').unwrap_or(bare.len());
    format!(
        "{}(patch_hash={hash}){}",
        &bare[..suffix_at],
        &bare[suffix_at..]
    )
}

/// Root-relative `path` re-expressed relative to workspace member
/// `importer`, both root-relative, in forward-slash form. Both are anchored
/// at `root`, the absolute project root, so an importer outside it
/// (`../sibling`) gets a path back through the root's own directory name,
/// as pnpm writes it. An absolute path means the same thing from anywhere
/// and is kept, as is a path with no relative form from the importer.
fn relative_to_importer(path: &Path, importer: &str, root: &Path) -> String {
    let forward = |p: &Path| p.to_string_lossy().replace('\\', "/");
    if path.is_absolute() {
        return forward(path);
    }
    let target = aube_util::path::normalize_lexical(&root.join(path));
    let base = aube_util::path::normalize_lexical(&root.join(importer));
    match pathdiff::diff_paths(&target, &base) {
        Some(rel) if rel.as_os_str().is_empty() => ".".to_string(),
        Some(rel) => forward(&rel),
        None => forward(path),
    }
}

/// Write a LockfileGraph as pnpm-lock.yaml v9 format to `path`, taking
/// the lockfile's own directory as the project root. Only correct when the
/// graph's importer keys and local paths are relative to that directory,
/// as in a project lockfile. A copy written elsewhere, such as under
/// `node_modules`, must use [`write_with_project_root`] with the real
/// project root, or a member's `link:` versions point at the wrong
/// directory. Kept for API compatibility; slated for removal in v3 (see
/// `V3.md`).
pub fn write(path: &Path, graph: &LockfileGraph, manifest: &PackageJson) -> Result<(), Error> {
    let lockfile_dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    write_with_project_root(path, lockfile_dir, graph, manifest)
}

/// The leading pnpm environment document (`packageManagerDependencies` /
/// `configDependencies`) of an existing `pnpm-lock*.yaml`, through its closing
/// `---` line. pnpm owns that document; dropping it makes `pnpm install
/// --frozen-lockfile` reject the rewritten lockfile.
fn leading_environment_document(path: &Path) -> Option<String> {
    let is_pnpm_lockfile = path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("pnpm-lock.") && name.ends_with(".yaml"));
    if !is_pnpm_lockfile {
        return None;
    }
    let content = std::fs::read_to_string(path).ok()?;
    let is_marker = |line: &str| {
        line.strip_prefix("---").is_some_and(|rest| {
            rest.trim().is_empty()
                || rest.trim_start().starts_with('#') && rest.starts_with([' ', '\t'])
        })
    };
    let mut offset = content.len() - content.trim_start_matches('\u{feff}').len();
    let mut lines = content[offset..].split_inclusive('\n');
    // Comments and blank lines may precede the opening marker.
    loop {
        let line = lines.next()?;
        offset += line.len();
        let trimmed = line.trim();
        if is_marker(line.trim_end_matches(['\r', '\n'])) {
            break;
        }
        if !trimmed.is_empty() && !trimmed.starts_with('#') {
            return None;
        }
    }
    let body_start = offset;
    for line in lines {
        offset += line.len();
        if is_marker(line.trim_end_matches(['\r', '\n'])) {
            let body = &content[body_start..offset - line.len()];
            let document: yaml_serde::Value = yaml_serde::from_str(body).ok()?;
            let importer = &document["importers"]["."];
            let owned = importer.get("packageManagerDependencies").is_some()
                || importer.get("configDependencies").is_some();
            return owned.then(|| content[..offset].to_string());
        }
    }
    None
}

/// Write a LockfileGraph as a pnpm lockfile to `path`: at v9, or at v13
/// for a `pnpm-lock.yaml` whose graph asks for it
/// ([`crate::LockfileSettings::pnpm_lockfile_format`]) or, when it does
/// not say, that replaces a v13 file.
/// `project_root` is the directory the graph's importer keys and local
/// paths are relative to: the lockfile's own directory for a project
/// lockfile, but not for a copy kept under `node_modules`.
pub fn write_with_project_root(
    path: &Path,
    project_root: &Path,
    graph: &LockfileGraph,
    manifest: &PackageJson,
) -> Result<(), Error> {
    let environment = leading_environment_document(path);
    let native_pnpm_aliases = path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(is_pnpm_lockfile_name);
    let requested_format = graph.settings.pnpm_lockfile_format;
    // A file that exists but cannot be read is not replaced, even when the
    // graph names a format: its format and its environment document are
    // unknown.
    let existing = if native_pnpm_aliases {
        match std::fs::read_to_string(path) {
            Ok(content) => Some(content),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(Error::Io(path.to_path_buf(), err)),
        }
    } else {
        None
    };
    let next_format = native_pnpm_aliases
        && match requested_format {
            Some(format) => format == crate::PnpmLockfileFormat::V13,
            None => existing
                .as_deref()
                .is_some_and(super::next::declares_next_format),
        };
    // Fingerprints already in this file, so a re-resolve that rebuilds the
    // graph from registry metadata keeps them.
    let committed_files = if native_pnpm_aliases {
        BTreeMap::new()
    } else {
        committed_package_files(path)
    };
    // `filesFingerprint` is aube's own; a pnpm lockfile stays as pnpm
    // writes it.
    let package_files = |pkg: &crate::LockedPackage| {
        if native_pnpm_aliases || pkg.local_source.is_some() {
            return None;
        }
        let integrity = pkg.integrity.as_deref()?;
        pkg.files
            .clone()
            .or_else(|| committed_files.get(integrity).cloned())
    };
    // Patch identities are part of the pnpm v9 format itself, so
    // aube-lock.yaml records them too; otherwise the same patched
    // package serializes differently depending on whether the graph
    // came from a parse or a fresh resolve.
    let patch_hashes = pnpm_patch_hashes(path, &graph.patched_dependencies)?;
    // Member `link:` versions are written relative to the member; anchoring
    // both at the absolute project root lets an importer outside it reach
    // a target inside it.
    let project_root =
        std::path::absolute(project_root).unwrap_or_else(|_| project_root.to_path_buf());
    let patch_hash_for = |pkg: &crate::LockedPackage| -> Option<&str> {
        patch_hashes
            .get(&pkg.spec_key())
            .or_else(|| {
                pkg.alias_of
                    .as_ref()
                    .and_then(|name| patch_hashes.get(&format!("{name}@{}", pkg.version)))
            })
            .map(String::as_str)
    };
    // Nested peers are translated before their parent. Index unchanged heads
    // so an inner URL/patch rewrite cannot hide a contextualized parent's
    // source or registry alias when no peer-free package entry exists.
    let peer_packages: BTreeMap<_, _> = graph
        .packages
        .iter()
        .map(|(key, pkg)| (key.split('(').next().unwrap_or(key), pkg))
        .collect();
    // Translate a peer reference from aube's internal FS-safe
    // hashed dep_path (`request@url+<hash>` / `request@git+<hash>`) to the
    // resolved spec pnpm writes inside a peer suffix
    // (`request@https://codeload.…/tar.gz/<sha>`). The reference is itself a
    // package key, so a direct lookup yields the target's source. Registry
    // peers use the declared patch hash, including peers with nested contexts.
    // Restricted to git / remote-tarball so it stays the exact inverse of
    // the reader's `shared_local_dep_path` pass (which only re-derives those
    // two kinds); `file:` / `link:` peers never occur in practice and a
    // one-sided translation would break the round-trip.
    let peer_reference_to_spec = |reference: &str| -> Option<String> {
        let head = reference.split('(').next().unwrap_or(reference);
        let pkg = graph
            .packages
            .get(reference)
            .or_else(|| peer_packages.get(head).copied());
        let translated = match pkg.and_then(|pkg| pkg.local_source.as_ref()) {
            Some(local @ (LocalSource::Git(_) | LocalSource::RemoteTarball(_))) => {
                let (name, _) = parse_dep_path(head)?;
                let suffix = reference.find('(').map_or("", |i| &reference[i..]);
                format!("{name}@{}{suffix}", local.specifier())
            }
            _ => reference.to_string(),
        };
        let hash = patch_hashes
            .get(head)
            .map(String::as_str)
            .or_else(|| pkg.and_then(patch_hash_for));
        Some(with_patch_hash(&translated, hash))
    };
    // A git or remote-tarball package that carries peers has one snapshot per
    // peer context, keyed `<name>@<spec>(<peer>@<version>)` like a registry
    // package. Without the suffix, importers that resolve different peer
    // versions would share one key and the later snapshot would overwrite the
    // earlier. The reader keys the same two kinds by context.
    let peer_suffix = |local: &LocalSource, dep_path: &str| -> String {
        match local {
            LocalSource::Git(_) | LocalSource::RemoteTarball(_) => dep_path
                .find('(')
                .map_or_else(String::new, |i| dep_path[i..].to_string()),
            _ => String::new(),
        }
    };
    let decorate_patch_hash = |value: &str, pkg: Option<&crate::LockedPackage>| -> String {
        let rewritten = rewrite_peer_suffix(value, &peer_reference_to_spec);
        pkg.map(|pkg| with_patch_hash(&rewritten, patch_hash_for(pkg)))
            .unwrap_or(rewritten)
    };
    // A fresh resolve wires a `workspace:` dependency to the member's
    // `name@version` with no package entry. pnpm records that edge as
    // `link:<path>`, and refuses a lockfile that names a version it has no
    // package for. Members are the importers, so their names and versions
    // come from their manifests; a member without a version is keyed `0.0.0`,
    // as the resolver keys it.
    let workspace_links: BTreeMap<String, &str> = graph
        .importers
        .keys()
        .filter_map(|importer| {
            let member =
                PackageJson::from_path(&project_root.join(importer).join("package.json")).ok()?;
            let dep_path = version_to_dep_path(
                member.name.as_deref()?,
                member.version.as_deref().unwrap_or("0.0.0"),
            );
            Some((dep_path, importer.as_str()))
        })
        .collect();
    let mut importers = BTreeMap::new();
    let exclude_links = graph.settings.exclude_links_from_lockfile;
    for (importer_path, deps) in &graph.importers {
        let mut importer = WritableImporter::default();

        for dep in deps {
            // Specifier sources, in priority order:
            //   1. The specifier recorded on the DirectDep. For workspace
            //      importers this is the only manifest-local specifier the
            //      writer has, because `manifest` is the root package.json.
            //      Hoisted auto-installed peers also use this path.
            //   2. The root manifest entry for old hand-built graphs that
            //      omitted DirectDep.specifier.
            //   3. Fall back to `*` as a last resort.
            let root_manifest_specifier = (importer_path == ".")
                .then(|| match dep.dep_type {
                    DepType::Production => manifest.dependencies.get(&dep.name),
                    DepType::Dev => manifest.dev_dependencies.get(&dep.name),
                    DepType::Optional => manifest.optional_dependencies.get(&dep.name),
                })
                .flatten()
                .map(|s| s.as_str());
            let specifier = dep
                .specifier
                .as_deref()
                .or(root_manifest_specifier)
                .unwrap_or("*");

            // `excludeLinksFromLockfile: true` drops `link:` dependencies
            // from importer dep maps so a change to what one points at
            // doesn't churn the lockfile. A `workspace:` dependency stays,
            // as in pnpm. The resolved source kind lives on the
            // LockedPackage the dep_path points to. So does a ranged sibling
            // in a project's own lockfile, described as such a package,
            // since the drift check would read it as newly added if it went.
            // A `catalog:` reference to a `link:` entry is a link too.
            let declared = match specifier.strip_prefix("catalog:") {
                Some(catalog) => graph
                    .catalogs
                    .get(if catalog.is_empty() {
                        "default"
                    } else {
                        catalog
                    })
                    .and_then(|entries| entries.get(&dep.name))
                    .map_or(specifier, |entry| entry.specifier.as_str()),
                None => specifier,
            };
            if exclude_links
                && declared.starts_with("link:")
                && matches!(
                    graph
                        .packages
                        .get(&dep.dep_path)
                        .and_then(|p| p.local_source.as_ref()),
                    Some(LocalSource::Link(_))
                )
            {
                continue;
            }
            if exclude_links
                && !specifier.starts_with("workspace:")
                && !graph.packages.contains_key(&dep.dep_path)
                && workspace_links.contains_key(&dep.dep_path)
            {
                continue;
            }

            // Local deps render with the canonical `file:<path>` /
            // `link:<path>` specifier, not the FS-safe encoded form
            // that lives in `dep_path`.
            let mut version = if let Some(local) = graph
                .packages
                .get(&dep.dep_path)
                .and_then(|p| p.local_source.as_ref())
            {
                match local {
                    // pnpm records a member's `link:` and `workspace:` links
                    // relative to the member (for `link:`, also a target
                    // that an override supplied); the graph keeps them
                    // relative to the root.
                    LocalSource::Link(path)
                        if importer_path != "."
                            && (specifier.starts_with("link:")
                                || specifier.starts_with("workspace:")) =>
                    {
                        format!(
                            "link:{}",
                            relative_to_importer(path, importer_path, &project_root)
                        )
                    }
                    _ => format!("{}{}", local.specifier(), peer_suffix(local, &dep.dep_path)),
                }
            } else if !graph.packages.contains_key(&dep.dep_path)
                && let Some(member) = workspace_links.get(&dep.dep_path)
            {
                format!(
                    "link:{}",
                    relative_to_importer(Path::new(member), importer_path, &project_root)
                )
            } else if native_pnpm_aliases
                && let Some(pkg) = graph.packages.get(&dep.dep_path)
                && let Some(real_name) = pkg.alias_of.as_deref()
            {
                format!("{real_name}@{}", dep_path_tail(&dep.dep_path, &dep.name))
            } else {
                dep.dep_path
                    .strip_prefix(&format!("{}@", dep.name))
                    .unwrap_or(&dep.dep_path)
                    .to_string()
            };
            let target = graph
                .packages
                .get(&dep.dep_path)
                .or_else(|| graph.packages.get(&peerless_dep_path(&dep.name, &version)));
            version = decorate_patch_hash(&version, target);

            let spec = WritableDepSpec {
                specifier: specifier.to_string(),
                version,
            };

            match dep.dep_type {
                DepType::Production => {
                    importer
                        .dependencies
                        .get_or_insert_with(BTreeMap::new)
                        .insert(dep.name.clone(), spec);
                }
                DepType::Dev => {
                    importer
                        .dev_dependencies
                        .get_or_insert_with(BTreeMap::new)
                        .insert(dep.name.clone(), spec);
                }
                DepType::Optional => {
                    importer
                        .optional_dependencies
                        .get_or_insert_with(BTreeMap::new)
                        .insert(dep.name.clone(), spec);
                }
            }
        }

        // Runtime pins render as synthetic deps on the root importer
        // (pnpm 10.14+ shape): `node: {specifier: runtime:^24.4.0,
        // version: runtime:24.4.1}`. Only the root carries them — the
        // pin comes from the root manifest's devEngines.
        if importer_path == "." {
            for (name, pin) in &graph.runtimes {
                let spec = WritableDepSpec {
                    specifier: format!("runtime:{}", pin.specifier),
                    version: format!("runtime:{}", pin.version),
                };
                let slot = if pin.dev {
                    importer.dev_dependencies.get_or_insert_with(BTreeMap::new)
                } else {
                    importer.dependencies.get_or_insert_with(BTreeMap::new)
                };
                slot.insert(name.clone(), spec);
            }
        }

        if let Some(skipped) = graph.skipped_optional_dependencies.get(importer_path)
            && !skipped.is_empty()
        {
            let mut map: BTreeMap<String, WritableDepSpec> = BTreeMap::new();
            for (name, specifier) in skipped {
                map.insert(
                    name.clone(),
                    WritableDepSpec {
                        specifier: specifier.clone(),
                        // No installed version on this platform — use a
                        // sentinel that's still parseable as a dep_path
                        // tail by `parse_dep_path` if older code happens
                        // to walk it.
                        version: "0.0.0".to_string(),
                    },
                );
            }
            importer.skipped_optional_dependencies = Some(map);
        }

        importers.insert(importer_path.clone(), importer);
    }

    // pnpm v9 splits the lockfile into two sections:
    //   `packages:` — keyed by the canonical `name@version` (no peer suffix),
    //                 holds the integrity hash and declared peer deps. The
    //                 same package-version with two different peer contexts
    //                 dedupes to a single entry here.
    //   `snapshots:` — keyed by the full contextualized dep_path including
    //                  any `(peer@ver)` suffix, holds the resolved
    //                  `dependencies:` map that the linker walks.
    //
    // We dedupe the packages map via BTreeMap::insert so repeated canonical
    // keys (one per peer context) collapse cleanly, and we take the last
    // writer's integrity/peer decls — they should all agree because they
    // come from the same canonical package.
    let mut packages = BTreeMap::new();
    for pkg in graph.packages.values() {
        // Local deps use the canonical specifier in their key (e.g.
        // `foo@file:./vendor/foo`) so pnpm can read the lockfile.
        // `link:` deps are omitted from the packages section entirely,
        // matching pnpm. `exec:` has no pnpm resolution analogue, so
        // keep it out too instead of writing a package key with no
        // resolution block.
        // Non-registry transitive entries (github overrides, remote
        // tarballs fetched by URL) keep the URL in their dep-path key
        // and carry the real semver on `pkg.version`. `tarball_url`
        // carries the URL through the graph — when the dep-path's
        // version segment is that same URL, the entry was parsed from
        // a URL-keyed pnpm snapshot and needs to round-trip under the
        // same URL key. Paired with the parser's `version_is_http_url
        // && tarball_url.is_some()` gate.
        let url_keyed = pkg
            .tarball_url
            .as_ref()
            .is_some_and(|url| parse_dep_path(&pkg.dep_path).is_some_and(|(_, v)| v == *url));
        let canonical = match pkg.local_source.as_ref() {
            Some(LocalSource::Link(_)) | Some(LocalSource::Exec(_)) => continue,
            Some(local) => format!("{}@{}", pkg.name, local.specifier()),
            None => {
                if native_pnpm_aliases && let Some(real_name) = pkg.alias_of.as_deref() {
                    version_to_dep_path(real_name, &pkg.version)
                } else if pkg.alias_of.is_some()
                    && pkg.dep_path.starts_with(&format!("{}@npm:", pkg.name))
                {
                    pkg.canonical_dep_path()
                } else if url_keyed {
                    // Strip any peer suffix; the packages section keys the
                    // canonical form (no peer contexts), the snapshots
                    // section keys the full dep_path.
                    let (name, version) = parse_dep_path(&pkg.dep_path)
                        .unwrap_or_else(|| (pkg.name.clone(), pkg.version.clone()));
                    format!("{name}@{version}")
                } else {
                    version_to_dep_path(&pkg.name, &pkg.version)
                }
            }
        };
        // pnpm records a `peerDependencies: { x: '*' }` entry for every
        // `peerDependenciesMeta` key a package declares without an explicit
        // range (the classic case is debug's optional `supports-color`,
        // shipped only under `peerDependenciesMeta`). `LockedPackage`'s
        // helper folds those `*` ranges in so the packages entry matches
        // pnpm byte-for-byte; doing it at write time keeps the optional
        // peer out of peer-context resolution (which would bind it to an
        // unrelated copy in the tree and grow spurious dep-path suffixes).
        let peer_deps = {
            let deps = pkg.peer_dependencies_with_meta_defaults();
            if deps.is_empty() { None } else { Some(deps) }
        };
        // pnpm drops `optional: false` entries rather than writing them,
        // and rejects an entry without `optional` as a broken lockfile.
        let peer_meta: BTreeMap<_, _> = pkg
            .peer_dependencies_meta
            .iter()
            .filter(|(_, v)| v.optional)
            .map(|(k, _)| (k.clone(), WritablePeerDepMeta { optional: true }))
            .collect();
        let peer_meta = if peer_meta.is_empty() {
            None
        } else {
            Some(peer_meta)
        };
        // Always render the path through `path_posix()` so the
        // lockfile uses forward slashes regardless of the host OS —
        // a lockfile written on Windows must resolve identically on
        // Unix and vice versa. `Path::display()` honors the host
        // separator, so it would leak `\` into the YAML.
        let is_jsr_registry_pkg = pkg.registry_name().starts_with("@jsr/");
        let preserve_tarball_url = graph.settings.lockfile_include_tarball_url
            || is_jsr_registry_pkg
            || pkg
                .extra_meta
                .get(crate::EXTRA_PRESERVE_TARBALL_URL)
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            || registry_tarball_url_is_not_derivable(
                pkg.registry_name(),
                &pkg.version,
                pkg.tarball_url.as_deref(),
            );
        debug_assert!(
            !is_jsr_registry_pkg || pkg.tarball_url.is_some(),
            "JSR packages must preserve dist.tarball for cold lockfile installs"
        );
        let resolution = match pkg.local_source.as_ref() {
            Some(local @ LocalSource::Directory(_)) => Some(WritableResolution {
                integrity: None,
                git_hosted: false,
                directory: Some(local.path_posix()),
                tarball: None,
                commit: None,
                repo: None,
                type_: Some("directory".to_string()),
                path: None,
                variants: None,
            }),
            Some(local @ LocalSource::Tarball(_)) => Some(WritableResolution {
                integrity: native_pnpm_aliases.then(|| pkg.integrity.clone()).flatten(),
                git_hosted: false,
                directory: None,
                tarball: Some(format!("file:{}", local.path_posix())),
                commit: None,
                repo: None,
                type_: None,
                path: None,
                variants: None,
            }),
            Some(LocalSource::Link(_)) | Some(LocalSource::Exec(_)) => None,
            Some(local @ LocalSource::Portal(_)) => Some(WritableResolution {
                integrity: None,
                git_hosted: false,
                directory: Some(local.path_posix()),
                tarball: None,
                commit: None,
                repo: None,
                type_: Some("directory".to_string()),
                path: None,
                variants: None,
            }),
            Some(LocalSource::Git(g)) => Some(WritableResolution {
                integrity: g.integrity.clone().or_else(|| pkg.integrity.clone()),
                git_hosted: false,
                directory: None,
                tarball: None,
                commit: Some(g.resolved.clone()),
                repo: Some(g.url.clone()),
                type_: Some("git".to_string()),
                // pnpm v9 emits `path: /<sub>` (with leading `/`) on
                // the resolution block when a git dep was installed
                // with a `&path:/<sub>` selector. Keep the same shape
                // so byte-identical round-trips survive.
                path: g.subpath.as_ref().map(|s| format!("/{s}")),
                variants: None,
            }),
            Some(LocalSource::RemoteTarball(t)) => Some(WritableResolution {
                integrity: if t.integrity.is_empty() {
                    None
                } else {
                    Some(t.integrity.clone())
                },
                git_hosted: t.git_hosted || super::tarball_url_is_hosted_git(&t.url),
                directory: None,
                tarball: Some(t.url.clone()),
                commit: None,
                repo: None,
                type_: None,
                path: None,
                variants: None,
            }),
            None if url_keyed => {
                // URL-keyed transitive entries (github overrides, etc.)
                // typically carry no integrity — just the tarball URL
                // in `resolution:`. Gating on `pkg.integrity` would
                // silently drop the tarball on round-trip, and a
                // re-parse would then have no way to fetch the package.
                Some(WritableResolution {
                    integrity: pkg.integrity.clone(),
                    git_hosted: pkg.registry_git_hosted
                        || pkg
                            .tarball_url
                            .as_deref()
                            .is_some_and(super::tarball_url_is_hosted_git),
                    directory: None,
                    tarball: pkg.tarball_url.clone(),
                    commit: None,
                    repo: None,
                    type_: None,
                    path: None,
                    variants: None,
                })
            }
            None if pkg.integrity.is_some() || preserve_tarball_url => Some(WritableResolution {
                integrity: pkg.integrity.clone(),
                git_hosted: pkg.registry_git_hosted
                    || pkg
                        .tarball_url
                        .as_deref()
                        .is_some_and(super::tarball_url_is_hosted_git),
                directory: None,
                // Emit the full registry tarball URL when the setting
                // opts in. JSR packages are the exception: npm.jsr.io
                // uses opaque `dist.tarball` paths that cannot be
                // reconstructed from package name + version, so the
                // URL must be preserved for cold installs from the
                // lockfile.
                tarball: if preserve_tarball_url {
                    pkg.tarball_url.clone()
                } else {
                    None
                },
                commit: None,
                repo: None,
                type_: None,
                path: None,
                variants: None,
            }),
            None => None,
        };
        // Mirror pnpm: emit `version:` alongside the resolution block
        // for URL-keyed transitive entries so tooling that matches
        // packages by (name, version) still has a handle on the real
        // semver. Ordinary registry entries skip this — the key already
        // carries the version, and adding a field would diverge from
        // byte-for-byte pnpm output.
        //
        // Freshly-resolved remote tarballs (codeload hosted-git deps,
        // pkg.pr.new, etc.) key their `packages:` entry by the URL via
        // `specifier()`, but their internal `dep_path` is the hashed
        // `url+<hash>` form, so `url_keyed` is false. pnpm still records
        // the real semver in a `version:` field next to the codeload
        // resolution (`node-expat@https://codeload…: { …, version: 2.4.3 }`),
        // so emit it for `RemoteTarball` too — otherwise a fresh resolve
        // drops the field and drifts from a re-read lockfile (and pnpm).
        // pnpm also records the manifest semver next to a local tarball
        // and a git package, and peer checks on a lockfile install need it. A placeholder for
        // an unrecorded version is not written, so it can't pass as real.
        // A transitive git package read from a lockfile carries its URL as
        // the version, which the fetch step reads the source from, so a git
        // package records only a real semver.
        let write_version = (url_keyed
            || matches!(
                pkg.local_source,
                Some(LocalSource::RemoteTarball(_) | LocalSource::Tarball(_))
            )
            || (matches!(pkg.local_source, Some(LocalSource::Git(_)))
                && aube_util::semver::Version::parse(&pkg.version).is_ok()))
            && !pkg.extra_meta.contains_key(crate::EXTRA_UNKNOWN_VERSION);
        let write_version = write_version.then(|| pkg.version.clone());
        let files = package_files(pkg);
        packages.insert(
            canonical,
            WritablePackageInfo {
                resolution,
                version: write_version,
                // pnpm drops every engines entry whose value is exactly
                // `*` and omits the field when nothing survives
                // (updateLockfile.ts: `if (version === '*') continue`).
                // Mirror that so e.g. `engines: {node: '*'}` never lands
                // in the lockfile, while real constraints (including the
                // array-shaped `{'0': node >=0.6.0}` pnpm keeps verbatim)
                // are preserved.
                engines: {
                    let filtered: BTreeMap<String, String> = pkg
                        .engines
                        .iter()
                        .filter(|(_, v)| v.as_str() != "*")
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect();
                    (!filtered.is_empty()).then_some(filtered)
                },
                cpu: pkg.cpu.to_vec(),
                os: pkg.os.to_vec(),
                libc: pkg.libc.to_vec(),
                deprecated: pkg
                    .extra_meta
                    .get("deprecated")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                files_fingerprint: files.as_ref().map(|f| f.fingerprint.clone()),
                has_install_script: files.as_ref().is_some_and(|f| f.has_install_script),
                executable_files: files
                    .as_ref()
                    .map(|f| f.executable_files.clone())
                    .unwrap_or_default(),
                has_bin: !pkg.bin.is_empty(),
                peer_dependencies: peer_deps,
                peer_dependencies_meta: peer_meta,
                bundled_dependencies: (native_pnpm_aliases && !pkg.bundled_dependencies.is_empty())
                    .then(|| pkg.bundled_dependencies.clone()),
                alias_of: (!native_pnpm_aliases)
                    .then(|| pkg.alias_of.clone())
                    .flatten(),
            },
        );
    }

    // Runtime pin packages entries: `node@runtime:24.4.1` with a
    // `variations` resolution carrying one binary artifact per
    // platform (pnpm 10.14+ shape). The matching snapshot entry is
    // empty — runtimes have no dependencies.
    for (name, pin) in &graph.runtimes {
        let variants: Vec<WritableRuntimeVariant> = pin
            .variants
            .iter()
            .map(|v| WritableRuntimeVariant {
                resolution: WritableRuntimeBinaryResolution {
                    archive: v.archive.clone(),
                    bin: if v.bin_is_bare_string && v.bin.len() == 1 {
                        WritableRuntimeBin::Single(
                            v.bin
                                .values()
                                .next()
                                .expect("bin.len() == 1 checked above")
                                .clone(),
                        )
                    } else {
                        WritableRuntimeBin::Map(v.bin.clone())
                    },
                    integrity: if v.integrity.is_empty() {
                        None
                    } else {
                        Some(v.integrity.clone())
                    },
                    prefix: v.prefix.clone(),
                    type_: "binary",
                    url: v.url.clone(),
                },
                targets: v
                    .targets
                    .iter()
                    .map(|t| WritableRuntimeTarget {
                        cpu: t.cpu.clone(),
                        libc: t.libc.clone(),
                        os: t.os.clone(),
                    })
                    .collect(),
            })
            .collect();
        packages.insert(
            format!("{name}@runtime:{}", pin.version),
            WritablePackageInfo {
                resolution: Some(WritableResolution {
                    integrity: None,
                    git_hosted: false,
                    directory: None,
                    tarball: None,
                    commit: None,
                    repo: None,
                    type_: Some("variations".to_string()),
                    path: None,
                    variants: Some(variants),
                }),
                version: Some(pin.version.clone()),
                engines: None,
                cpu: Vec::new(),
                os: Vec::new(),
                libc: Vec::new(),
                deprecated: None,
                files_fingerprint: None,
                has_install_script: false,
                executable_files: Vec::new(),
                has_bin: pin.has_bin,
                peer_dependencies: None,
                peer_dependencies_meta: None,
                bundled_dependencies: None,
                alias_of: None,
            },
        );
    }

    // Translate internal dep_path tails (`git+<hash>`, `url+<hash>`,
    // `file+<hash>`) to the specifier form pnpm expects in snapshot
    // dependency maps (`<url>#<sha>` for git, raw URL for tarball,
    // `file:<path>` for local). Registry deps keep their plain semver
    // values. The target package's `local_source` is authoritative:
    // the tail alone doesn't encode the URL.
    let rewrite_local_deps = |deps: BTreeMap<String, String>| -> BTreeMap<String, String> {
        deps.into_iter()
            .map(|(name, value)| {
                let dp = version_to_dep_path(&name, &value);
                let target = graph
                    .packages
                    .get(&dp)
                    .or_else(|| graph.packages.get(&peerless_dep_path(&name, &value)));
                let rewritten = if let Some(target) = target
                    && let Some(ref local) = target.local_source
                {
                    format!("{}{}", local.specifier(), peer_suffix(local, &value))
                } else if target.is_none()
                    && let Some(member) = workspace_links.get(&dp)
                {
                    format!("link:{member}")
                } else if native_pnpm_aliases
                    && let Some(target) = target
                    && let Some(real_name) = target.alias_of.as_deref()
                {
                    format!("{real_name}@{}", dep_path_tail(&dp, &name))
                } else {
                    value
                };
                let rewritten = decorate_patch_hash(&rewritten, target);
                (name, rewritten)
            })
            .collect()
    };
    let mut snapshots = BTreeMap::new();
    for (dep_path, pkg) in &graph.packages {
        // `link:` deps are omitted from snapshots (pnpm parity). `exec:`
        // is omitted for the same reason it is omitted from packages:
        // pnpm has no resolution shape for generated packages.
        // Other local deps use the canonical specifier key so pnpm's
        // parser lines them up with the packages entry above.
        let mut key = match pkg.local_source.as_ref() {
            Some(LocalSource::Link(_)) | Some(LocalSource::Exec(_)) => continue,
            Some(local) => format!(
                "{}@{}{}",
                pkg.name,
                local.specifier(),
                peer_suffix(local, dep_path)
            ),
            None => {
                if native_pnpm_aliases && let Some(real_name) = pkg.alias_of.as_deref() {
                    format!("{real_name}@{}", dep_path_tail(dep_path, &pkg.name))
                } else {
                    dep_path.clone()
                }
            }
        };
        key = decorate_patch_hash(&key, Some(pkg));
        let pkg_deps = rewrite_local_deps(pkg.dependencies.clone());
        let pkg_opt_deps = rewrite_local_deps(pkg.optional_dependencies.clone());
        snapshots.insert(
            key,
            WritableSnapshot {
                dependencies: {
                    let mut deps = pkg_deps;
                    for name in pkg_opt_deps.keys() {
                        deps.remove(name);
                    }
                    if deps.is_empty() { None } else { Some(deps) }
                },
                optional_dependencies: if pkg_opt_deps.is_empty() {
                    None
                } else {
                    Some(pkg_opt_deps)
                },
                transitive_peer_dependencies: if pkg.transitive_peer_dependencies.is_empty() {
                    None
                } else {
                    Some(pkg.transitive_peer_dependencies.clone())
                },
                optional: if pkg.optional { Some(true) } else { None },
                bundled_dependencies: if native_pnpm_aliases || pkg.bundled_dependencies.is_empty()
                {
                    None
                } else {
                    Some(pkg.bundled_dependencies.clone())
                },
            },
        );
    }

    // Empty snapshot entries for runtime pins (`node@runtime:24.4.1: {}`),
    // matching pnpm's writer.
    for (name, pin) in &graph.runtimes {
        snapshots.insert(
            format!("{name}@runtime:{}", pin.version),
            WritableSnapshot {
                dependencies: None,
                optional_dependencies: None,
                transitive_peer_dependencies: None,
                optional: None,
                bundled_dependencies: None,
            },
        );
    }

    let time = pruned_time_entries(graph, native_pnpm_aliases);

    let catalogs = if graph.catalogs.is_empty() {
        None
    } else {
        Some(
            graph
                .catalogs
                .iter()
                .map(|(name, entries)| {
                    let inner: BTreeMap<String, WritableCatalogEntry> = entries
                        .iter()
                        .map(|(pkg, e)| {
                            (
                                pkg.clone(),
                                WritableCatalogEntry {
                                    specifier: e.specifier.clone(),
                                    version: e.version.clone(),
                                },
                            )
                        })
                        .collect();
                    (name.clone(), inner)
                })
                .collect(),
        )
    };

    let lockfile = WritablePnpmLockfile {
        lockfile_version: "9.0".to_string(),
        settings: writable_settings(&graph.settings, path, native_pnpm_aliases),
        catalogs,
        // Skipped at serialization time when empty so the YAML stays
        // byte-identical to a no-overrides install.
        overrides: if graph.overrides.is_empty() {
            None
        } else {
            Some(graph.overrides.clone())
        },
        // Already `sha256-`-prefixed (or `None`) on the graph; emitted
        // verbatim. pnpm omits these when absent, and `skip_serializing_if`
        // mirrors that.
        package_extensions_checksum: graph.package_extensions_checksum.clone(),
        pnpmfile_checksum: graph.pnpmfile_checksum.clone(),
        ignored_optional_dependencies: if graph.ignored_optional_dependencies.is_empty() {
            None
        } else {
            Some(
                graph
                    .ignored_optional_dependencies
                    .iter()
                    .cloned()
                    .collect(),
            )
        },
        // pnpm v11 stores selector -> normalized patch-content SHA-256.
        // Skipped when empty to keep parity with no-patch installs.
        patched_dependencies: (!patch_hashes.is_empty()).then_some(patch_hashes),
        time,
        importers,
        packages,
        snapshots,
    };

    let body = if next_format {
        let document =
            serde_json::to_value(&lockfile).map_err(|e| Error::parse(path, e.to_string()))?;
        // The graph keeps overrides sorted, and pnpm writes them in
        // config order, which the replaced file still has.
        let overrides_order = existing
            .as_deref()
            .map(super::next::overrides_order)
            .unwrap_or_default();
        super::next::to_next(&document, &overrides_order).map_err(|reason| {
            Error::PnpmLockfileV13NotRepresentable {
                path: path.to_path_buf(),
                reason,
            }
        })?
    } else {
        let yaml =
            yaml_serde::to_string(&lockfile).map_err(|e| Error::parse(path, e.to_string()))?;
        reformat_for_pnpm_parity(&yaml)
    };
    let yaml = match environment {
        Some(environment) => environment + &body,
        None => body,
    };
    // Atomic via tempfile + persist. Crash, Ctrl+C, or AV
    // quarantine during the write used to leave the user with a
    // truncated pnpm-lock.yaml on disk, next install failed to
    // parse and the user thought their lockfile was gone. See
    // atomic_write_lockfile for full rationale.
    crate::atomic_write_lockfile(path, yaml.as_bytes())?;
    Ok(())
}

/// Whether `tarball_url` differs from the standard
/// `<registry>/<name>/-/<basename>-<version>.tgz` layout, i.e. whether
/// the lockfile has to record it because it can't be re-derived on
/// read. A missing URL is derivable.
pub fn registry_tarball_url_is_not_derivable(
    name: &str,
    version: &str,
    tarball_url: Option<&str>,
) -> bool {
    let Some(url) = tarball_url else {
        return false;
    };
    let basename = name.rsplit('/').next().unwrap_or(name);
    let expected_suffix = format!("/-/{basename}-{version}.tgz");
    let path_only = url.split_once('?').map_or(url, |(path, _)| path);
    let path_only = path_only
        .split_once('#')
        .map_or(path_only, |(path, _)| path);
    !path_only.ends_with(&expected_suffix)
}

fn pruned_time_entries(
    graph: &LockfileGraph,
    native_pnpm_aliases: bool,
) -> Option<BTreeMap<String, String>> {
    if graph.times.is_empty() {
        return None;
    }

    let mut time = BTreeMap::new();
    for deps in graph.importers.values() {
        for dep in deps {
            let Some(pkg) = graph.packages.get(&dep.dep_path) else {
                tracing::debug!(
                    dep_path = %dep.dep_path,
                    "direct importer dep missing from package table while pruning pnpm time entries"
                );
                continue;
            };
            if pkg.local_source.is_some() {
                continue;
            }
            let name = if native_pnpm_aliases {
                pkg.alias_of.as_deref().unwrap_or(dep.name.as_str())
            } else {
                dep.name.as_str()
            };
            let tail = dep_path_tail(&dep.dep_path, &dep.name);
            let version = tail.split('(').next().unwrap_or(tail);
            let key = version_to_dep_path(name, version);
            let internal_key = version_to_dep_path(&dep.name, version);
            let value = graph
                .times
                .get(&key)
                .or_else(|| graph.times.get(&internal_key))
                .or_else(|| {
                    (!native_pnpm_aliases)
                        .then_some(pkg.alias_of.as_deref())
                        .flatten()
                        .and_then(|real_name| {
                            graph.times.get(&version_to_dep_path(real_name, version))
                        })
                });
            if let Some(value) = value {
                time.insert(key, value.clone());
            }
        }
    }

    (!time.is_empty()).then_some(time)
}

// -- Writable serde types for pnpm-lock.yaml v9 --

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WritablePnpmLockfile {
    lockfile_version: String,
    settings: BTreeMap<String, serde_json::Value>,
    /// pnpm v9 emits a top-level `catalogs:` map immediately after
    /// `settings:` and before `overrides:` — see pnpm's
    /// `sortLockfileKeys` ROOT_KEYS order (lockfileVersion, settings,
    /// catalogs, overrides, packageExtensionsChecksum, pnpmfileChecksum,
    /// patchedDependencies, importers, packages). Field order matters
    /// because we serialize through yaml_serde and want byte-for-byte
    /// parity with pnpm. Skipped when empty so a no-catalogs install
    /// stays byte-identical to pnpm output.
    #[serde(skip_serializing_if = "Option::is_none")]
    catalogs: Option<BTreeMap<String, BTreeMap<String, WritableCatalogEntry>>>,
    // pnpm v9 places `overrides:` after `catalogs:` and before
    // `packageExtensionsChecksum:`. Field order matters because we
    // serialize through yaml_serde and want byte-for-byte parity with
    // pnpm output (the field is skipped when empty).
    #[serde(skip_serializing_if = "Option::is_none")]
    overrides: Option<BTreeMap<String, String>>,
    /// pnpm v9's top-level `packageExtensionsChecksum:` — emitted right
    /// after `overrides:` and before `pnpmfileChecksum:` when the
    /// effective config declares any `packageExtensions`. Already
    /// carries pnpm's `sha256-` prefix. Skipped when absent so a
    /// no-extensions install stays byte-identical to pnpm.
    #[serde(skip_serializing_if = "Option::is_none")]
    package_extensions_checksum: Option<String>,
    /// pnpm v9's top-level `pnpmfileChecksum:` — emitted immediately
    /// after `packageExtensionsChecksum:` and before
    /// `patchedDependencies:` when a local pnpmfile participates.
    /// Skipped when absent for byte-identical output.
    #[serde(skip_serializing_if = "Option::is_none")]
    pnpmfile_checksum: Option<String>,
    /// pnpm v9+ top-level `patchedDependencies:` — preserved so a
    /// bun→aube-lock conversion keeps the user's patches and a
    /// re-emit doesn't strip the block. pnpm emits this block right
    /// after `pnpmfileChecksum:` and before `importers:`, so the field
    /// order here follows the same sequence for byte-identical output.
    #[serde(skip_serializing_if = "Option::is_none")]
    patched_dependencies: Option<BTreeMap<String, String>>,
    /// pnpm v9 emits a top-level `time:` map when `resolution-mode=time-based`
    /// is active. Keyed by canonical `name@version`; values are ISO-8601
    /// publish timestamps pulled from the registry packument. Placed
    /// after `overrides:` and before `importers:` to match pnpm's
    /// field order.
    #[serde(skip_serializing_if = "Option::is_none")]
    time: Option<BTreeMap<String, String>>,
    importers: BTreeMap<String, WritableImporter>,
    packages: BTreeMap<String, WritablePackageInfo>,
    /// pnpm v9 emits a top-level `ignoredOptionalDependencies:` array
    /// after `packages:` and before `snapshots:` when the root
    /// manifest's `pnpm.ignoredOptionalDependencies` is non-empty.
    /// Skipped when empty so a no-ignored install stays byte-for-byte
    /// identical to pnpm's output.
    #[serde(skip_serializing_if = "Option::is_none")]
    ignored_optional_dependencies: Option<Vec<String>>,
    snapshots: BTreeMap<String, WritableSnapshot>,
}

/// Build the `settings:` header the way pnpm 12 does: every key sorted
/// alphabetically, with `autoInstallPeers` and `excludeLinksFromLockfile`
/// always present and the rest (pnpm-lock.yaml only) only when the current
/// configuration put them in `graph.settings.extra`.
///
/// Entries of the lockfile being replaced survive only when aube does not
/// derive them from configuration ([`crate::DERIVED_PNPM_SETTING_KEYS`]),
/// so a changed config never keeps a stale value.
fn writable_settings(
    settings: &crate::LockfileSettings,
    path: &Path,
    native_pnpm: bool,
) -> BTreeMap<String, serde_json::Value> {
    let mut out = BTreeMap::new();
    if native_pnpm {
        out = existing_unmodeled_settings(path);
        out.retain(|key, _| !crate::DERIVED_PNPM_SETTING_KEYS.contains(&key.as_str()));
        out.extend(settings.extra.clone());
    }
    out.insert(
        "autoInstallPeers".into(),
        settings.auto_install_peers.into(),
    );
    out.insert(
        "excludeLinksFromLockfile".into(),
        settings.exclude_links_from_lockfile.into(),
    );
    if settings.lockfile_include_tarball_url {
        out.insert("lockfileIncludeTarballUrl".into(), true.into());
    }
    out
}

/// `settings:` entries of the lockfile being replaced that aube doesn't
/// model. pnpm compares them on a frozen install, so dropping them on a
/// rewrite makes pnpm reject the file.
fn existing_unmodeled_settings(path: &Path) -> BTreeMap<String, serde_json::Value> {
    let Ok(content) = crate::read_lockfile(path) else {
        return BTreeMap::new();
    };
    let raw = if super::next::declares_next_format(&content) {
        super::next::to_raw(&content).ok()
    } else {
        super::raw::parse_raw_lockfile(&content).ok()
    };
    raw.and_then(|raw| raw.settings)
        .map(|settings| settings.extra)
        .unwrap_or_default()
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct WritableImporter {
    #[serde(skip_serializing_if = "Option::is_none")]
    dependencies: Option<BTreeMap<String, WritableDepSpec>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dev_dependencies: Option<BTreeMap<String, WritableDepSpec>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    optional_dependencies: Option<BTreeMap<String, WritableDepSpec>>,
    /// Optionals the resolver intentionally skipped on this importer's
    /// platform — round-tripped so drift detection can distinguish
    /// "previously skipped" from "newly added". Aube-specific extension
    /// to pnpm v9's importer schema; the field is omitted when empty so
    /// no-skip projects stay byte-identical to pnpm output.
    #[serde(skip_serializing_if = "Option::is_none")]
    skipped_optional_dependencies: Option<BTreeMap<String, WritableDepSpec>>,
}

#[derive(Debug, Serialize)]
struct WritableDepSpec {
    specifier: String,
    version: String,
}

#[derive(Debug, Serialize)]
struct WritableCatalogEntry {
    specifier: String,
    version: String,
}

// Field order is alphabetical by *serialized* key name to match pnpm's
// sorted-key lockfile emitter (it runs every `resolution:` map through
// `sortKeys`). The cases this spans:
//   registry  → {integrity}  /  {integrity, tarball}
//   directory → {directory, type: directory}
//   git       → {commit, integrity?, path?, repo, type: git}
//   codeload  → {gitHosted, integrity, tarball}   (hosted-git tarball)
//   runtime   → {type: variations, variants}
// Serde serializes in declaration order regardless of `rename`, so the
// fields are declared in the order of their renamed names (`gitHosted`,
// `type`) — not the Rust identifiers.
#[derive(Debug, Serialize)]
struct WritableResolution {
    // Git resolution fields (pnpm v9 `{type: git, repo, commit}` form).
    #[serde(skip_serializing_if = "Option::is_none")]
    commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    directory: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not", rename = "gitHosted")]
    git_hosted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    integrity: Option<String>,
    /// pnpm `&path:/<sub>` selector — emitted with leading `/` to
    /// match pnpm's own writer.
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tarball: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "type")]
    type_: Option<String>,
    /// `type: variations` artifact list for runtime pins. `None` for
    /// every ordinary package resolution.
    #[serde(skip_serializing_if = "Option::is_none")]
    variants: Option<Vec<WritableRuntimeVariant>>,
}

/// `integrity` → committed files of the lockfile currently at `path`. Empty
/// when there is none, or it can't be read.
pub fn committed_package_files(
    path: &Path,
) -> BTreeMap<String, crate::package_files::PackageFiles> {
    #[derive(Deserialize)]
    struct Committed {
        #[serde(default)]
        packages: BTreeMap<String, super::raw::RawPackageInfo>,
    }
    let Ok(content) = std::fs::read_to_string(path) else {
        return BTreeMap::new();
    };
    // Skips a second parse of lockfiles that record nothing. A key can only
    // be spelled without the literal text by escaping it.
    if !content.contains("filesFingerprint") && !content.contains('\\') {
        return BTreeMap::new();
    }
    let Ok(committed) = yaml_serde::from_str::<Committed>(&content) else {
        return BTreeMap::new();
    };
    committed
        .packages
        .into_values()
        .filter_map(|mut info| {
            info.executable_files.sort();
            Some((
                info.resolution?.integrity?,
                crate::package_files::PackageFiles {
                    fingerprint: info.files_fingerprint?,
                    has_install_script: info.has_install_script,
                    executable_files: info.executable_files,
                },
            ))
        })
        .collect()
}

/// One `variants:` entry of a runtime pin's `variations` resolution.
/// Field order is alphabetical (`resolution` before `targets`),
/// matching pnpm's sorted-key lockfile emitter.
#[derive(Debug, Serialize)]
struct WritableRuntimeVariant {
    resolution: WritableRuntimeBinaryResolution,
    targets: Vec<WritableRuntimeTarget>,
}

/// pnpm `BinaryResolution` — alphabetical field order to match pnpm's
/// sorted-key emitter.
#[derive(Debug, Serialize)]
struct WritableRuntimeBinaryResolution {
    archive: String,
    bin: WritableRuntimeBin,
    #[serde(skip_serializing_if = "Option::is_none")]
    integrity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prefix: Option<String>,
    #[serde(rename = "type")]
    type_: &'static str,
    url: String,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum WritableRuntimeBin {
    /// Bare-string form (`bin: bin/node`) — a single executable named
    /// after the runtime itself.
    Single(String),
    Map(BTreeMap<String, String>),
}

#[derive(Debug, Serialize)]
struct WritableRuntimeTarget {
    cpu: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    libc: Option<String>,
    os: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WritablePeerDepMeta {
    // Only optional peers are ever constructed (non-optional entries are
    // filtered out at the call site), matching pnpm's lockfiles.
    optional: bool,
}

// Field order matches pnpm v9's `packages:` entries: resolution, then
// engines, then os/cpu/libc, then hasBin, then peerDependencies /
// peerDependenciesMeta. Don't reorder.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WritablePackageInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    resolution: Option<WritableResolution>,
    /// Real semver for non-registry entries (remote tarball / git),
    /// where the dep-path key is a URL rather than a version. pnpm
    /// emits this field so tooling that reads lockfile entries by
    /// `(name, version)` still finds the right semver. Omitted for
    /// ordinary registry entries — the version lives in the key.
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    /// pnpm writes `engines: {node: '>=8'}` in flow form immediately
    /// after `resolution:` when the package declared any engines —
    /// minus entries whose value is exactly `*`, which pnpm drops (so a
    /// manifest's `engines: {node: '*'}` yields no `engines:` line).
    /// Emitted as a block map here — `reformat_for_pnpm_parity` flips it
    /// to flow form to match pnpm byte-for-byte.
    #[serde(skip_serializing_if = "Option::is_none")]
    engines: Option<BTreeMap<String, String>>,
    // pnpm v9 emits `cpu`, then `os`, then `libc` after `engines` and
    // before `hasBin` (see pnpm's `sortLockfileKeys` ORDERED_KEYS:
    // cpu=6, os=7, libc=8). Keep this order to stay byte-identical with
    // pnpm-written lockfiles for native packages. `reformat_for_pnpm_parity`
    // flips each of these block sequences to flow form (`cpu: [arm64]`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    cpu: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    os: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    libc: Vec<String>,
    /// Registry deprecation reason. pnpm emits `deprecated: <reason>`
    /// right after `cpu`/`os`/`libc` and before `hasBin` (verified
    /// against pnpm v11 output for `request` / `coffee-script` /
    /// `fsevents`). Skipped when absent so non-deprecated packages stay
    /// byte-identical to pnpm.
    #[serde(skip_serializing_if = "Option::is_none")]
    deprecated: Option<String>,
    /// `aube-lock.yaml` only. See [`crate::package_files`].
    #[serde(skip_serializing_if = "Option::is_none")]
    files_fingerprint: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    has_install_script: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    executable_files: Vec<String>,
    /// pnpm emits `hasBin: true` only when the package has executables;
    /// `hasBin: false` is never written. Skip the default to match.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    has_bin: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    peer_dependencies: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    peer_dependencies_meta: Option<BTreeMap<String, WritablePeerDepMeta>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bundled_dependencies: Option<Vec<String>>,
    /// Real registry name for npm-alias deps. Aube-specific extension
    /// (pnpm encodes aliases in the snapshot key itself — e.g.
    /// `odd-alias@npm:is-odd@3.0.1` — but aube keys by `alias@version`
    /// for linker simplicity, so the real name has to round-trip
    /// out-of-band via this field). Omitted for non-aliased packages
    /// so non-alias lockfiles stay byte-identical to pnpm's output.
    #[serde(skip_serializing_if = "Option::is_none")]
    alias_of: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WritableSnapshot {
    // Order mirrors pnpm's `LockfilePackageSnapshot` emit order
    // (dependencies → optionalDependencies → transitivePeerDependencies
    // → optional) so a parse-then-write round-trip stays diff-clean
    // against pnpm's own output. `bundledDependencies` is not in pnpm's
    // snapshot schema (lives on `LockfilePackageInfo`, pre-existing
    // aube quirk) — placed last so it does not split the pnpm-
    // canonical block.
    #[serde(skip_serializing_if = "Option::is_none")]
    dependencies: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    optional_dependencies: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    transitive_peer_dependencies: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    optional: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bundled_dependencies: Option<Vec<String>>,
}

/// `pnpm-lock.yaml` and its git-branch variants `pnpm-lock.<branch>.yaml`.
pub(super) fn is_pnpm_lockfile_name(name: &str) -> bool {
    name == "pnpm-lock.yaml"
        || name
            .strip_prefix("pnpm-lock.")
            .is_some_and(|rest| rest.ends_with(".yaml") && rest.len() > ".yaml".len())
}

#[cfg(test)]
mod tests {
    use super::{relative_to_importer, with_patch_hash};
    use proptest::prelude::*;
    use std::path::Path;

    #[test]
    fn replaces_every_stale_patch_hash_suffix() {
        let value = "1.0.0(patch_hash=old)(react@19)(patch_hash=duplicate)";
        assert_eq!(
            with_patch_hash(value, Some("current")),
            "1.0.0(patch_hash=current)(react@19)"
        );
    }

    proptest! {
        #[test]
        fn replacing_own_patch_hash_preserves_nested_peer_hashes(
            version in "[0-9]{1,3}\\.[0-9]{1,3}\\.[0-9]{1,3}",
            own_hash in "[a-f0-9]{64}",
            peer_hash in "[a-f0-9]{64}",
        ) {
            let suffix = format!("(@scope/peer@{version}(patch_hash={peer_hash})(nested@1.0.0))");
            let bare = format!("{version}{suffix}");
            let patched = with_patch_hash(&bare, Some(&own_hash));
            prop_assert_eq!(&patched, &format!("{version}(patch_hash={own_hash}){suffix}"));
            prop_assert_eq!(with_patch_hash(&patched, Some(&own_hash)), patched.clone());
            prop_assert_eq!(with_patch_hash(&patched, None), bare);
        }
    }

    #[test]
    fn member_link_paths_become_member_relative() {
        let root = Path::new("/ws/proj");
        let rel =
            |path: &str, importer: &str| relative_to_importer(Path::new(path), importer, root);
        assert_eq!(rel("packages/a/vendor/x", "packages/a"), "vendor/x");
        assert_eq!(rel("libs/y", "packages/a"), "../../libs/y");
        assert_eq!(rel("../outside", "packages/a"), "../../../outside");
        assert_eq!(rel("packages/a", "packages/a"), ".");
        // An importer outside the root reaches a root target through the
        // root's directory name.
        assert_eq!(rel("vendor/x", "../sibling"), "../proj/vendor/x");
        assert_eq!(rel("../sibling/vendor/x", "../sibling"), "vendor/x");
    }
}
