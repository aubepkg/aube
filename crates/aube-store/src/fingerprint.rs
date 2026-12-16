//! The files fingerprint `aube-lock.yaml` commits per package.
//!
//! This is a lockfile format: changing any step below invalidates every
//! committed value, so a new algorithm needs a new prefix.
//!
//! 1. List every file of the extracted package: its path relative to the
//!    package root with `/` separators, the lowercase hex BLAKE3 of its
//!    bytes, and whether it is executable (any `x` bit in its mode).
//!    Directories are not listed. Paths under a `node_modules/.bin/`
//!    directory are left out; a package manager writes those.
//! 2. A file that `package.json` declares as a command (`bin`, or anything
//!    under `directories.bin`) counts as executable, because linking the
//!    command sets the bit.
//! 3. Sort by path, byte-wise.
//! 4. Feed `path`, one NUL byte, the 64 hex characters, then `0x01` if
//!    executable else `0x00`, for each file, into one BLAKE3 hasher.
//! 5. The value is `blake3-` followed by the hex digest.

use crate::PackageIndex;
use std::collections::BTreeSet;

/// Prefix of a [`files_fingerprint`] value.
pub const FILES_FINGERPRINT_PREFIX: &str = "blake3-";

/// One file of a package tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    pub path: String,
    pub hex_hash: String,
    pub executable: bool,
}

pub(crate) fn hash_entries<'a>(entries: impl Iterator<Item = (&'a str, &'a str, bool)>) -> String {
    let mut entries: Vec<(&str, &str, bool)> = entries.collect();
    entries.sort_unstable();
    let mut hasher = blake3::Hasher::new();
    for (path, hex_hash, executable) in entries {
        hasher.update(path.as_bytes());
        hasher.update(b"\0");
        hasher.update(hex_hash.as_bytes());
        hasher.update(if executable { b"\x01" } else { b"\x00" });
    }
    hasher.finalize().to_hex().to_string()
}

/// Whether `path` sits under a `node_modules/.bin/` directory.
pub fn is_bin_link_path(path: &str) -> bool {
    path.starts_with("node_modules/.bin/") || path.contains("/node_modules/.bin/")
}

fn clean_relative(path: &str) -> String {
    path.replace('\\', "/")
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect::<Vec<_>>()
        .join("/")
}

/// The commands `package.json` declares, as `(command name, package path)`.
/// `paths` lists the package's files, used to expand `directories.bin`.
pub fn declared_bins<'a>(
    manifest: &serde_json::Value,
    paths: impl Iterator<Item = &'a str>,
) -> Vec<(String, String)> {
    let package_name = manifest.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let mut bins = Vec::new();
    match manifest.get("bin") {
        Some(serde_json::Value::String(path)) => {
            let command = package_name.rsplit('/').next().unwrap_or(package_name);
            bins.push((command.to_string(), clean_relative(path)));
        }
        Some(serde_json::Value::Object(map)) => {
            for (command, path) in map {
                if let Some(path) = path.as_str() {
                    bins.push((command.clone(), clean_relative(path)));
                }
            }
        }
        _ => {}
    }
    if let Some(dir) = manifest
        .pointer("/directories/bin")
        .and_then(|v| v.as_str())
        .map(clean_relative)
        .filter(|dir| !dir.is_empty())
    {
        let prefix = format!("{dir}/");
        for path in paths {
            if path.starts_with(&prefix) {
                let command = path.rsplit('/').next().unwrap_or(path);
                bins.push((command.to_string(), path.to_string()));
            }
        }
    }
    bins
}

/// The fingerprint of `entries` (steps 2–5 above). `manifest` is the
/// package's parsed `package.json`, when it has one.
pub fn files_fingerprint(entries: &[FileEntry], manifest: Option<&serde_json::Value>) -> String {
    let bins: BTreeSet<String> = manifest
        .map(|manifest| declared_bins(manifest, entries.iter().map(|e| e.path.as_str())))
        .unwrap_or_default()
        .into_iter()
        .map(|(_, path)| path)
        .collect();
    let hex = hash_entries(
        entries
            .iter()
            .filter(|e| !is_bin_link_path(&e.path))
            .map(|e| {
                (
                    e.path.as_str(),
                    e.hex_hash.as_str(),
                    e.executable || bins.contains(&e.path),
                )
            }),
    );
    format!("{FILES_FINGERPRINT_PREFIX}{hex}")
}

/// Whether imports may store different bytes than the tarball holds (store
/// compression unwraps self-compressed napi addons), which makes an index
/// unusable for computing a fingerprint.
pub fn store_rewrites_content() -> bool {
    crate::cas::store_compression_gate().is_some()
}

/// What an imported package's index says about its files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexFiles {
    pub fingerprint: String,
    /// Declares `preinstall` / `install` / `postinstall`, or ships a root
    /// `binding.gyp`.
    pub has_install_script: bool,
}

/// [`files_fingerprint`] of an imported package. Reads `package.json` back
/// from the store.
pub fn index_files(index: &PackageIndex) -> std::io::Result<IndexFiles> {
    let manifest = match index.get("package.json") {
        Some(file) => {
            let bytes = std::fs::read(&file.store_path)?;
            serde_json::from_slice::<serde_json::Value>(&bytes).ok()
        }
        None => None,
    };
    let entries: Vec<FileEntry> = index
        .iter()
        .map(|(path, file)| FileEntry {
            path: path.clone(),
            hex_hash: file.hex_hash.clone(),
            executable: file.executable,
        })
        .collect();
    let has_install_script = index.contains_key("binding.gyp")
        || manifest.as_ref().is_some_and(|manifest| {
            ["preinstall", "install", "postinstall"].iter().any(|hook| {
                manifest
                    .get("scripts")
                    .and_then(|scripts| scripts.get(hook))
                    .and_then(|v| v.as_str())
                    .is_some_and(|script| !script.is_empty())
            })
        });
    Ok(IndexFiles {
        fingerprint: files_fingerprint(&entries, manifest.as_ref()),
        has_install_script,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str, content: &[u8], executable: bool) -> FileEntry {
        FileEntry {
            path: path.to_string(),
            hex_hash: blake3::hash(content).to_hex().to_string(),
            executable,
        }
    }

    /// The value is committed to lockfiles, so it must never drift.
    #[test]
    fn fingerprint_is_stable() {
        let entries = [entry("index.js", b"x", false), entry("a/b", b"y", true)];
        let mut expected = Vec::new();
        for (path, content, executable) in [("a/b", b"y", 1u8), ("index.js", b"x", 0u8)] {
            expected.extend_from_slice(path.as_bytes());
            expected.push(0);
            expected.extend_from_slice(blake3::hash(content).to_hex().as_bytes());
            expected.push(executable);
        }
        assert_eq!(
            files_fingerprint(&entries, None),
            format!("blake3-{}", blake3::hash(&expected).to_hex())
        );
    }

    #[test]
    fn declared_bins_count_as_executable() {
        let manifest = serde_json::json!({"name": "@s/cli", "bin": "./bin/cli.js"});
        assert_eq!(
            files_fingerprint(&[entry("bin/cli.js", b"x", false)], Some(&manifest)),
            files_fingerprint(&[entry("bin/cli.js", b"x", true)], Some(&manifest)),
        );
        assert_eq!(
            declared_bins(&manifest, std::iter::empty()),
            vec![("cli".to_string(), "bin/cli.js".to_string())]
        );
    }

    #[test]
    fn bin_link_directories_are_ignored() {
        let base = [entry("index.js", b"x", false)];
        let with_shim = [
            entry("index.js", b"x", false),
            entry("node_modules/.bin/tool", b"shim", true),
        ];
        assert_eq!(
            files_fingerprint(&base, None),
            files_fingerprint(&with_shim, None)
        );
    }
}
