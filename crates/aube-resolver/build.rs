use std::collections::BTreeMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

mod primer_schema {
    include!("src/primer_schema.rs");
}

use primer_schema::Seed;

const DEV_TOP: usize = 100;
const RELEASE_TOP: usize = 2000;
// Each package keeps its newest `DEFAULT_VERSION_CAP` releases, plus the
// highest release of every major.minor line and every dist-tag target, plus
// the bare version strings of everything else (see
// scripts/generate-primer.mjs). The line maxima answer ranges on older lines
// that the newest releases miss, such as `typescript@^5` behind daily 6.x/7.x
// builds or `tailwindcss@^3` behind 4.x; the version list lets the resolver
// go to the registry when the registry's pick is a release the primer omits.
// Measured on the top 2000 (December 2026), against the 124k distinct
// (package, range) pairs those packages declare on each other: newest 100
// alone answered 36.5% of them, newest 50 with line maxima and tags 42.3%.
// The embedded primer grew from 11.84 MB to 12.84 MB, almost all of it the
// version lists. Raising the newest count instead buys little: newest 400
// answers fewer of the vlt benchmark fixtures' ranges than newest 50 with
// line maxima, for 1.7x the releases.
const DEFAULT_VERSION_CAP: usize = 50;
const FAST_COMPRESSION_LEVEL: i32 = 10;
const RELEASE_CI_COMPRESSION_LEVEL: i32 = 19;
const POPULAR_NAMES_TOP: usize = 100_000;
const POPULAR_NAMES_FORMAT: u32 = 1;
// Bump when the on-disk rkyv schema (`src/primer_schema.rs`) changes
// in a layout-breaking way. The on-disk `primer-topN-vM-sK.rkyv.zst`
// artifact is gitignored, so older `sK` files orphan harmlessly and
// the new `sK+1` is regenerated on the next build.
const PRIMER_DATA_SCHEMA: u32 = 7;

fn main() {
    let manifest_dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let source = std::env::var_os("AUBE_PRIMER_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let top = primer_top();
            let version_cap = version_cap();
            manifest_dir.join("data").join(format!(
                "primer-top{top}-v{version_cap}-s{PRIMER_DATA_SCHEMA}.rkyv.zst"
            ))
        });
    let popular_names_source = std::env::var_os("AUBE_POPULAR_NAMES_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            manifest_dir.join("data").join(format!(
                "popular-top{POPULAR_NAMES_TOP}-v{POPULAR_NAMES_FORMAT}.json"
            ))
        });

    println!("cargo:rerun-if-env-changed=AUBE_PRIMER_PATH");
    println!("cargo:rerun-if-env-changed=AUBE_POPULAR_NAMES_PATH");
    println!("cargo:rerun-if-env-changed=AUBE_PRIMER_TOP");
    println!("cargo:rerun-if-env-changed=AUBE_PRIMER_VERSION_CAP");
    println!("cargo:rerun-if-env-changed=AUBE_REQUIRE_PRIMER");
    watch_if_exists(&popular_names_source);
    let json = source.with_extension("json");

    if !source.is_file() {
        if std::env::var_os("AUBE_PRIMER_PATH").is_some() {
            panic!(
                "AUBE_PRIMER_PATH does not point to a file: {}",
                source.display()
            );
        }
        let generated = if json.is_file() {
            match std::fs::read(&json) {
                Ok(input) => {
                    compress_json_primer(&json, &input, &source);
                    let _ = std::fs::remove_file(&json);
                    true
                }
                // Another build sharing this checkout (a second target dir,
                // e.g. `cargo check` and `cargo test` run side by side)
                // already compressed the JSON and removed it.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && source.is_file() => true,
                Err(e) => panic!("failed to read primer JSON {}: {e}", json.display()),
            }
        } else {
            let script = manifest_dir
                .parent()
                .and_then(Path::parent)
                .map(|w| w.join("scripts/generate-primer.mjs"));
            matches!(&script, Some(s) if s.is_file())
                && generate(&manifest_dir, &out_dir, &source, primer_top())
        };
        if !generated {
            if primer_required() {
                panic!(
                    "metadata primer is required, but {} was missing and could not be generated",
                    source.display()
                );
            }
            // No primer data file and no working generator. Three cases:
            //   1. published crate / downstream consumer (no script),
            //   2. cross-rs Docker container building Linux release
            //      binaries (script visible via mount, but no `node`),
            //   3. Fedora COPR mock chroot building the SRPM (script in
            //      tarball, but no `node`).
            // Ship an empty primer; runtime falls back to network packument
            // fetches.
            let fallback_names = write_package_blob(&out_dir, &[]);
            write_popular_names_blob(&out_dir, &popular_names_source, &fallback_names);
            return;
        }
    }

    watch_if_exists(&source);
    watch_if_exists(&json);

    let bytes = std::fs::read(&source)
        .unwrap_or_else(|e| panic!("failed to read primer {}: {e}", source.display()));
    let fallback_names = write_package_blob(&out_dir, &bytes);
    write_popular_names_blob(&out_dir, &popular_names_source, &fallback_names);
}

// Watching a path that has never existed leaves cargo unable to record a
// baseline mtime, so it reruns the build script forever. Fall back to the
// nearest existing ancestor dir, whose own mtime changes once the path (or
// a directory leading to it) is created, so later appearance is still seen.
fn watch_if_exists(path: &Path) {
    if path.is_file() {
        println!("cargo:rerun-if-changed={}", path.display());
        return;
    }
    let mut ancestor = path.parent();
    while let Some(dir) = ancestor {
        if dir.is_dir() {
            println!("cargo:rerun-if-changed={}", dir.display());
            return;
        }
        ancestor = dir.parent();
    }
}

fn primer_top() -> usize {
    if let Some(top) = std::env::var_os("AUBE_PRIMER_TOP") {
        return top
            .to_string_lossy()
            .parse()
            .expect("AUBE_PRIMER_TOP must be a positive integer");
    }
    match std::env::var("PROFILE").as_deref() {
        Ok("release" | "release-native" | "release-pgo") => RELEASE_TOP,
        _ => DEV_TOP,
    }
}

fn version_cap() -> usize {
    if let Some(cap) = std::env::var_os("AUBE_PRIMER_VERSION_CAP") {
        return cap
            .to_string_lossy()
            .parse()
            .expect("AUBE_PRIMER_VERSION_CAP must be a positive integer");
    }
    DEFAULT_VERSION_CAP
}

fn generate(manifest_dir: &Path, out_dir: &Path, source: &Path, top: usize) -> bool {
    let workspace = manifest_dir
        .parent()
        .and_then(Path::parent)
        .expect("resolver crate lives under crates/aube-resolver");
    // The intermediate JSON goes in this build's own OUT_DIR, not next to
    // `source`: builds sharing one checkout with separate target dirs run this
    // script at the same time, and a shared JSON path let one build delete the
    // file another was about to read.
    let json = out_dir.join(source.with_extension("json").file_name().unwrap());
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();

    let status = match Command::new("node")
        .arg(workspace.join("scripts/generate-primer.mjs"))
        .arg("--top")
        .arg(top.to_string())
        .arg("--versions")
        .arg(version_cap().to_string())
        .arg("--out")
        .arg(&json)
        .status()
    {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            println!(
                "cargo:warning=node not found in PATH; shipping empty primer \
                 (runtime falls back to network packument fetches)"
            );
            return false;
        }
        Err(e) => {
            if primer_required() {
                panic!("failed to run scripts/generate-primer.mjs: {e}");
            }
            println!(
                "cargo:warning=failed to run scripts/generate-primer.mjs: {e}; \
                 shipping empty primer (runtime falls back to network packument fetches)"
            );
            return false;
        }
    };
    if !status.success() {
        if primer_required() {
            panic!("scripts/generate-primer.mjs failed");
        }
        println!(
            "cargo:warning=scripts/generate-primer.mjs failed; shipping empty primer \
             (runtime falls back to network packument fetches)"
        );
        let _ = std::fs::remove_file(&json);
        return false;
    }

    let input = std::fs::read(&json)
        .unwrap_or_else(|e| panic!("failed to read primer JSON {}: {e}", json.display()));
    compress_json_primer(&json, &input, source);
    let _ = std::fs::remove_file(json);
    true
}

fn compress_json_primer(json: &Path, input: &[u8], source: &Path) {
    let primer: BTreeMap<String, Seed> = serde_json::from_slice(input)
        .unwrap_or_else(|e| panic!("failed to parse primer JSON {}: {e}", json.display()));
    let archived = rkyv::to_bytes::<rkyv::rancor::Error>(&primer).unwrap();
    let compressed =
        zstd::stream::encode_all(Cursor::new(archived), primer_compression_level()).unwrap();
    write_atomically(source, &compressed);
}

// `source` lives in the shared checkout, so a concurrent build may be reading
// it while this one writes. Write a private temp file and rename it into place
// so readers only ever see a complete primer.
fn write_atomically(path: &Path, bytes: &[u8]) {
    use std::io::Write;

    // Created with `create_new` so no two writers ever share an inode, even
    // builds in separate PID namespaces (containers sharing a bind-mounted
    // checkout) that happen to have the same PID.
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    let (tmp, mut file) = (0u32..)
        .find_map(|attempt| {
            let mut tmp_name = path.file_name().unwrap().to_os_string();
            tmp_name.push(format!(".tmp-{}-{nanos}-{attempt}", std::process::id()));
            let tmp = path.with_file_name(tmp_name);
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
            {
                Ok(file) => Some((tmp, file)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
                Err(e) => panic!("failed to create {}: {e}", tmp.display()),
            }
        })
        .unwrap();
    file.write_all(bytes)
        .unwrap_or_else(|e| panic!("failed to write {}: {e}", tmp.display()));
    drop(file);
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        // Windows refuses to replace a file another process has open. A
        // concurrent build already put an equivalent primer there.
        if !path.is_file() {
            panic!("failed to move {} into place: {e}", path.display());
        }
    }
}

fn write_package_blob(out_dir: &Path, compressed: &[u8]) -> Vec<String> {
    let mut blob = Vec::new();
    let mut index = Vec::new();
    let mut newest_modified: Option<String> = None;
    if !compressed.is_empty() {
        let archived = zstd::stream::decode_all(Cursor::new(compressed)).unwrap();
        let primer =
            rkyv::from_bytes::<BTreeMap<String, Seed>, rkyv::rancor::Error>(&archived).unwrap();
        for (name, seed) in primer {
            if let Some(modified) = seed.packument.modified.as_deref()
                && is_registry_timestamp(modified)
                && newest_modified.as_deref() < Some(modified)
            {
                newest_modified = Some(modified.to_string());
            }
            let archived = rkyv::to_bytes::<rkyv::rancor::Error>(&seed).unwrap();
            let compressed =
                zstd::stream::encode_all(Cursor::new(archived), primer_compression_level())
                    .unwrap();
            let offset = blob.len();
            let len = compressed.len();
            blob.extend_from_slice(&compressed);
            index.push((name, offset, len));
        }
    }
    if primer_required() && index.is_empty() {
        panic!("metadata primer is required, but the embedded primer is empty");
    }
    // The resolver trusts the primer for publishes up to this time. It comes
    // from the primer's contents, not from the file's modification time or the
    // clock, so the same primer always compiles to the same crate: a fresh
    // clone, a restored cache or a downloaded artifact all change the file's
    // time, and every crate above this one would be rebuilt for it. The newest
    // registry modification is never later than the fetch that reported it.
    if let Some(newest_modified) = newest_modified {
        println!("cargo:rustc-env=AUBE_PRIMER_NEWEST_MODIFIED={newest_modified}");
    }
    std::fs::write(out_dir.join("primer-packages.bin"), blob).unwrap();

    let mut generated =
        "static PRIMER_BLOB: &[u8] = include_bytes!(concat!(env!(\"OUT_DIR\"), \"/primer-packages.bin\"));\nstatic PRIMER_INDEX: &[(&str, usize, usize)] = &[\n"
            .to_string();
    let fallback_names = index.iter().map(|(name, _, _)| name.clone()).collect();
    for (name, offset, len) in index {
        generated.push_str(&format!("    ({name:?}, {offset}, {len}),\n"));
    }
    generated.push_str(
        "];\nstatic POPULAR_NAMES_BLOB: &[u8] = include_bytes!(concat!(env!(\"OUT_DIR\"), \"/popular-names.bin\"));\n",
    );
    std::fs::write(out_dir.join("primer_index.rs"), generated).unwrap();
    fallback_names
}

// `YYYY-MM-DDTHH:MM:SS.mmmZ`, the form the npm registry writes and the
// resolver's release-age cutoff uses. Strings of this form sort by time.
fn is_registry_timestamp(value: &str) -> bool {
    value.len() == 24
        && value.bytes().enumerate().all(|(i, byte)| match i {
            4 | 7 => byte == b'-',
            10 => byte == b'T',
            13 | 16 => byte == b':',
            19 => byte == b'.',
            23 => byte == b'Z',
            _ => byte.is_ascii_digit(),
        })
}

fn write_popular_names_blob(out_dir: &Path, source: &Path, fallback_names: &[String]) {
    let names = if source.is_file() {
        let input = std::fs::read(source).unwrap_or_else(|e| {
            panic!(
                "failed to read popular package names {}: {e}",
                source.display()
            )
        });
        serde_json::from_slice::<Vec<String>>(&input).unwrap_or_else(|e| {
            panic!(
                "failed to parse popular package names {}: {e}",
                source.display()
            )
        })
    } else {
        if std::env::var_os("AUBE_POPULAR_NAMES_PATH").is_some() || primer_required() {
            panic!(
                "popular package names are required, but {} was missing",
                source.display()
            );
        }
        fallback_names.to_vec()
    };
    if primer_required() && names.len() != POPULAR_NAMES_TOP {
        panic!(
            "popular package names must contain exactly {POPULAR_NAMES_TOP} entries, found {}",
            names.len()
        );
    }
    let mut seen = std::collections::BTreeSet::new();
    for name in &names {
        if name.is_empty()
            || name.bytes().any(|byte| byte.is_ascii_whitespace())
            || !seen.insert(name)
        {
            panic!("popular package names contain an invalid or duplicate entry: {name:?}");
        }
    }
    let joined = names.join("\n");
    let compressed =
        zstd::stream::encode_all(Cursor::new(joined.as_bytes()), primer_compression_level())
            .unwrap();
    std::fs::write(out_dir.join("popular-names.bin"), compressed).unwrap();
}

fn primer_required() -> bool {
    matches!(
        std::env::var("AUBE_REQUIRE_PRIMER").as_deref(),
        Ok("1" | "true" | "TRUE" | "yes" | "YES")
    )
}

fn primer_compression_level() -> i32 {
    match std::env::var("PROFILE").as_deref() {
        Ok("release" | "release-native" | "release-pgo")
            if std::env::var_os("GITHUB_ACTIONS").is_some() =>
        {
            RELEASE_CI_COMPRESSION_LEVEL
        }
        _ => FAST_COMPRESSION_LEVEL,
    }
}
