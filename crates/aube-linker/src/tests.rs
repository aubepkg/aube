use super::*;
use aube_lockfile::dep_path_filename::{
    DEFAULT_VIRTUAL_STORE_DIR_MAX_LENGTH, dep_path_to_filename,
};
use aube_lockfile::{DepType, DirectDep, LockedPackage, LockfileGraph};
use aube_store::Store;

fn setup_store_with_files(dir: &Path) -> (Store, BTreeMap<String, aube_store::PackageIndex>) {
    let store = Store::at(dir.join("store/files"));

    let mut indices = BTreeMap::new();

    // foo@1.0.0 with index.js
    let foo_stored = store
        .import_bytes(b"module.exports = 'foo';", false)
        .unwrap();
    let mut foo_index = PackageIndex::default();
    foo_index.insert("index.js".to_string(), foo_stored);

    // foo also has package.json
    let foo_pkg = store
        .import_bytes(b"{\"name\":\"foo\",\"version\":\"1.0.0\"}", false)
        .unwrap();
    foo_index.insert("package.json".to_string(), foo_pkg);
    indices.insert("foo@1.0.0".to_string(), foo_index);

    // bar@2.0.0 with index.js
    let bar_stored = store
        .import_bytes(b"module.exports = 'bar';", false)
        .unwrap();
    let mut bar_index = PackageIndex::default();
    bar_index.insert("index.js".to_string(), bar_stored);
    indices.insert("bar@2.0.0".to_string(), bar_index);

    (store, indices)
}

#[test]
fn refuses_modules_dir_at_or_outside_project() {
    for modules_dir in [".", "nested/..", "..", "../.."] {
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path().join("project");
        std::fs::create_dir_all(project_dir.join("nested")).unwrap();
        let marker = project_dir.join("package.json");
        std::fs::write(&marker, b"{}").unwrap();
        let store = Store::at(dir.path().join("store/files"));
        let linker = Linker::new(&store, LinkStrategy::Copy).with_modules_dir_name(modules_dir);

        let err = linker
            .link_all(&project_dir, &LockfileGraph::default(), &BTreeMap::new())
            .unwrap_err();

        assert!(matches!(err, Error::UnsafeModulesDir(_)));
        assert_eq!(std::fs::read(&marker).unwrap(), b"{}");
    }
}

#[cfg(unix)]
#[test]
fn refuses_modules_dir_symlink_to_project_root() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();
    std::os::unix::fs::symlink(&project_dir, project_dir.join("modules")).unwrap();
    let marker = project_dir.join("package.json");
    std::fs::write(&marker, b"{}").unwrap();
    let store = Store::at(dir.path().join("store/files"));
    let linker = Linker::new(&store, LinkStrategy::Copy).with_modules_dir_name("modules");

    let err = linker
        .link_all(&project_dir, &LockfileGraph::default(), &BTreeMap::new())
        .unwrap_err();

    assert!(matches!(err, Error::UnsafeModulesDir(_)));
    assert_eq!(std::fs::read(&marker).unwrap(), b"{}");
}

#[cfg(unix)]
#[test]
fn refuses_modules_dir_through_symlink_outside_project() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    let outside_dir = dir.path().join("outside");
    std::fs::create_dir_all(&project_dir).unwrap();
    std::fs::create_dir_all(&outside_dir).unwrap();
    std::os::unix::fs::symlink(&outside_dir, project_dir.join("modules")).unwrap();
    let marker = outside_dir.join("marker");
    std::fs::write(&marker, b"keep").unwrap();
    let store = Store::at(dir.path().join("store/files"));
    let linker =
        Linker::new(&store, LinkStrategy::Copy).with_modules_dir_name("modules/not-created");

    let err = linker
        .link_all(&project_dir, &LockfileGraph::default(), &BTreeMap::new())
        .unwrap_err();

    assert!(matches!(err, Error::UnsafeModulesDir(_)));
    assert_eq!(std::fs::read(&marker).unwrap(), b"keep");
}

#[test]
fn workspace_modes_refuse_modules_dir_at_or_outside_root() {
    for node_linker in [NodeLinker::Isolated, NodeLinker::Hoisted] {
        for modules_dir in [".", "nested/..", "..", "../.."] {
            let dir = tempfile::tempdir().unwrap();
            let project_dir = dir.path().join("project");
            std::fs::create_dir_all(project_dir.join("nested")).unwrap();
            let marker = project_dir.join("package.json");
            std::fs::write(&marker, b"{}").unwrap();
            let store = Store::at(dir.path().join("store/files"));
            let linker = Linker::new(&store, LinkStrategy::Copy)
                .with_node_linker(node_linker)
                .with_modules_dir_name(modules_dir);
            let mut graph = LockfileGraph::default();
            graph.importers.insert(".".to_string(), Vec::new());

            let err = linker
                .link_workspace(&project_dir, &graph, &BTreeMap::new(), &BTreeMap::new())
                .unwrap_err();

            assert!(matches!(err, Error::UnsafeModulesDir(_)));
            assert_eq!(std::fs::read(&marker).unwrap(), b"{}");
        }
    }
}

#[cfg(unix)]
#[test]
fn workspace_modes_refuse_importer_modules_dir_symlink_to_importer() {
    for node_linker in [NodeLinker::Isolated, NodeLinker::Hoisted] {
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path().join("project");
        let importer_dir = project_dir.join("packages/app");
        std::fs::create_dir_all(&importer_dir).unwrap();
        std::os::unix::fs::symlink(&importer_dir, importer_dir.join("modules")).unwrap();
        let marker = importer_dir.join("package.json");
        std::fs::write(&marker, b"{}").unwrap();
        let store = Store::at(dir.path().join("store/files"));
        let linker = Linker::new(&store, LinkStrategy::Copy)
            .with_node_linker(node_linker)
            .with_modules_dir_name("modules");
        let mut graph = LockfileGraph::default();
        graph
            .importers
            .insert("packages/app".to_string(), Vec::new());

        let err = linker
            .link_workspace(&project_dir, &graph, &BTreeMap::new(), &BTreeMap::new())
            .unwrap_err();

        assert!(matches!(err, Error::UnsafeModulesDir(_)));
        assert_eq!(std::fs::read(&marker).unwrap(), b"{}");
    }
}

fn make_graph() -> LockfileGraph {
    let mut packages = BTreeMap::new();

    let mut foo_deps = BTreeMap::new();
    foo_deps.insert("bar".to_string(), "2.0.0".to_string());

    packages.insert(
        "foo@1.0.0".to_string(),
        LockedPackage {
            name: "foo".to_string(),
            version: "1.0.0".to_string(),
            integrity: None,
            dependencies: foo_deps,
            dep_path: "foo@1.0.0".to_string(),
            ..Default::default()
        },
    );
    packages.insert(
        "bar@2.0.0".to_string(),
        LockedPackage {
            name: "bar".to_string(),
            version: "2.0.0".to_string(),
            integrity: None,
            dependencies: BTreeMap::new(),
            dep_path: "bar@2.0.0".to_string(),
            ..Default::default()
        },
    );

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "foo".to_string(),
            dep_path: "foo@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: None,
        }],
    );

    LockfileGraph {
        importers,
        packages,
        ..Default::default()
    }
}

#[test]
fn test_detect_strategy() {
    let dir = tempfile::tempdir().unwrap();
    let strategy = Linker::detect_strategy(dir.path());
    // The probe resolves a same-FS success to the OS-specific `auto`
    // strategy and a cross-FS failure to `Copy`. On macOS the same-FS
    // strategy is `ReflinkAuto` (APFS clonefile, with the auto-only
    // hardlink-before-copy fallback), elsewhere `Hardlink`. Whether the
    // tempdir's FS supports the same-mount link depends on the runner, so
    // accept the same-FS strategy or `Copy`, but reject the *other* OS's
    // same-FS strategy — that would mean the cfg gate resolved on the
    // wrong target. The probe must never yield the plain `Reflink`
    // explicit selections use.
    match strategy {
        LinkStrategy::Copy => {}
        LinkStrategy::Reflink => {
            panic!("`auto` probe must resolve same-FS to ReflinkAuto, never plain Reflink")
        }
        #[cfg(target_os = "macos")]
        LinkStrategy::ReflinkAuto => {}
        #[cfg(target_os = "macos")]
        LinkStrategy::Hardlink => panic!("macOS `auto` must resolve same-FS to ReflinkAuto"),
        #[cfg(not(target_os = "macos"))]
        LinkStrategy::Hardlink => {}
        #[cfg(not(target_os = "macos"))]
        LinkStrategy::ReflinkAuto => panic!("non-macOS `auto` must resolve same-FS to Hardlink"),
    }
}

// Representative dep_paths exercising every branch of
// `dep_path_to_filename`: plain, scoped (`/` → `+`), peer-context
// (parens flatten to `_`), uppercase (forces the BLAKE3 short-hash),
// and a long peer graph (overflows max_length → truncate + hash).
const ENCODE_FIXTURES: &[&str] = &[
    "foo@1.0.0",
    "@scope/bar@2.0.0",
    "baz@3.0.0(react@18.2.0)",
    "@ng/Core@17.0.0",
    "@fig/eslint-config-autocomplete@2.0.0(@typescript-eslint+eslint-plugin@7.18.0(@typescript-eslint+parser@7.18.0(eslint@8.57.1))(eslint@8.57.1))(@typescript-eslint+parser@7.18.0(eslint@8.57.1))(@withfig+eslint-plugin-fig-linter@1.4.1)(eslint@8.57.1)(eslint-plugin-compat@4.2.0(eslint@8.57.1))(typescript@5.9.3)",
];

// The link step's serial pre-pass now computes each package's local
// `.aube/<entry>` name and its virtual-store subdir once and threads
// them into the par_iter (and on into `ensure_in_virtual_store`),
// replacing what used to be 2-3 redundant `dep_path_to_filename`
// encodes per package. The hoist is only output-preserving if the
// value carried forward is byte-identical to what each eliminated
// recompute site would have produced.
//
// The eliminated sites all bottomed out at the SAME primitive
// composition: the local `.aube/` link name was
// `dep_path_to_filename(dep_path, max)`, and the shared-store target
// (the par_iter's `global_entry` and the now-removed `subdir` encode
// inside the public `ensure_in_virtual_store`) was
// `dep_path_to_filename(hashes.hashed_dep_path(dep_path), max)`. So the
// non-vacuous check is to recompute each carried value INDEPENDENTLY
// from `dep_path_to_filename` (and `GraphHashes::hashed_dep_path`)
// directly — NOT by re-calling the very wrapper under test — and assert
// the linker's `aube_dir_entry_name` / `virtual_store_subdir` outputs
// equal it. A `dep_path_to_filename(dep_path, max)` is what the linker
// builds at the eliminated `aube_dir.join(self.aube_dir_entry_name(..))`
// and `self.virtual_store.join(self.virtual_store_subdir(..))` sites, so
// if the hoist ever carried a value that diverged from that primitive,
// these fail.

fn linker_for_encode_test(dir: &Path, hashes: Option<GraphHashes>) -> Linker {
    let store = Store::at(dir.join("store/files"));
    let mut linker = Linker::new(&store, LinkStrategy::Copy);
    if let Some(h) = hashes {
        linker = linker.with_graph_hashes(h);
    }
    linker
}

#[test]
fn precomputed_entry_name_and_subdir_match_recompute_unhashed() {
    let dir = tempfile::tempdir().unwrap();
    let linker = linker_for_encode_test(dir.path(), None);

    for dep_path in ENCODE_FIXTURES {
        // The values the pre-pass carries forward into the par_iter and
        // on into `ensure_in_virtual_store_with_subdir`.
        let precomputed_entry = linker.aube_dir_entry_name(dep_path);
        let precomputed_subdir = linker.virtual_store_subdir(dep_path);

        // Independent recompute of what the eliminated recompute sites
        // produced: both the `.aube/` link name and (in the unhashed
        // mode, where `hashed_dep_path` is the identity) the shared-store
        // subdir bottom out at the same bare-dep_path encode. Built from
        // the primitive directly, NOT by re-calling the linker wrapper,
        // so this catches the hoist carrying any value that diverged from
        // what the original `aube_dir.join(aube_dir_entry_name(..))` /
        // `virtual_store.join(virtual_store_subdir(..))` sites encoded.
        let recompute = dep_path_to_filename(dep_path, DEFAULT_VIRTUAL_STORE_DIR_MAX_LENGTH);
        assert_eq!(
            precomputed_entry, recompute,
            "entry name diverged from the bare-dep_path encode for {dep_path}"
        );
        assert_eq!(
            precomputed_subdir, recompute,
            "unhashed subdir diverged from the bare-dep_path encode for {dep_path}"
        );

        // Cross-check: with no hash fold the two carried values must
        // coincide, so a hoist that swapped entry for subdir (or vice
        // versa) in the unhashed path would still produce correct output
        // here — the hashed test below is what pins their separation.
        assert_eq!(
            precomputed_entry, precomputed_subdir,
            "entry name and subdir must coincide in the unhashed mode for {dep_path}"
        );
    }
}

#[test]
fn precomputed_subdir_matches_recompute_with_graph_hashes() {
    // With graph hashes installed, `virtual_store_subdir` folds the
    // per-dep_path hash into the leaf before encoding, so it diverges
    // from `aube_dir_entry_name` (which never applies the hash). The
    // hoist carries the *subdir* (hashed) into `ensure_in_virtual_store`
    // and the *entry name* (unhashed) into the local `.aube/` link —
    // mixing them up would be a behavior change. Pin that each carried
    // value matches its independent primitive recompute and that the two
    // are distinct under hashing.
    let dir = tempfile::tempdir().unwrap();
    let mut node_hash = std::collections::BTreeMap::new();
    for (i, dep_path) in ENCODE_FIXTURES.iter().enumerate() {
        // A deterministic non-empty hex hash per dep_path.
        node_hash.insert(
            (*dep_path).to_string(),
            format!("{:016x}{:016x}", 0x0123_4567_89ab_cdefu64, i as u64),
        );
    }
    let hashes = GraphHashes { node_hash };
    let linker = linker_for_encode_test(dir.path(), Some(hashes.clone()));

    for dep_path in ENCODE_FIXTURES {
        let entry = linker.aube_dir_entry_name(dep_path);
        let subdir = linker.virtual_store_subdir(dep_path);

        // Independent recompute of the eliminated sites: the `.aube/`
        // link name is the bare-dep_path encode, while the shared-store
        // subdir is the encode of the hash-folded dep_path. Both built
        // from the primitives directly (`dep_path_to_filename` and
        // `hashed_dep_path`), NOT by re-calling the wrappers under test.
        let entry_recompute = dep_path_to_filename(dep_path, DEFAULT_VIRTUAL_STORE_DIR_MAX_LENGTH);
        let subdir_recompute = dep_path_to_filename(
            &hashes.hashed_dep_path(dep_path),
            DEFAULT_VIRTUAL_STORE_DIR_MAX_LENGTH,
        );
        assert_eq!(
            entry, entry_recompute,
            "entry name diverged from the bare-dep_path encode for {dep_path}"
        );
        assert_eq!(
            subdir, subdir_recompute,
            "hashed subdir diverged from the hash-folded encode for {dep_path}"
        );

        // And the hash genuinely makes the subdir differ from the entry
        // name, so the two values are not interchangeable — proving the
        // hoist must carry them separately. For short names the subdir
        // gains a visible `-<hex>` leaf suffix the entry lacks; for the
        // long peer-graph fixture the suffix is truncated off, but the
        // entry and subdir still differ because the BLAKE3 short-hash is
        // computed over different inputs (the hash-folded path vs. the
        // bare one), so the trailing hash diverges either way.
        assert_ne!(
            entry, subdir,
            "graph hash should make subdir differ from entry name for {dep_path}"
        );
    }
}

#[test]
fn test_link_all_handles_self_referential_dep_at_different_version() {
    // `react_ujs@3.3.0` (and other publish-script artifacts)
    // declares its own name as a dep at a *different* version
    // (`react_ujs: ^2.7.1`). The transitive-symlink pass would
    // try to create a symlink at `node_modules/react_ujs`,
    // which is exactly where the package's own files live —
    // EEXIST. Skip self-name deps regardless of version so
    // these install cleanly. `require('<self>')` from inside
    // the package then resolves to its own files, matching how
    // npm / pnpm / yarn end up after their hoisting passes.
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let store = Store::at(dir.path().join("store/files"));

    let mut indices = BTreeMap::new();
    let host_index_js = store.import_bytes(b"/* react_ujs 3.3.0 */", false).unwrap();
    let host_pkg_json = store
        .import_bytes(b"{\"name\":\"react_ujs\",\"version\":\"3.3.0\"}", false)
        .unwrap();
    let mut host_index = PackageIndex::default();
    host_index.insert("index.js".to_string(), host_index_js);
    host_index.insert("package.json".to_string(), host_pkg_json);
    indices.insert("react_ujs@3.3.0".to_string(), host_index);

    let mut host_deps = BTreeMap::new();
    // Self-reference at a different version, the shape that
    // triggered the EEXIST bug.
    host_deps.insert("react_ujs".to_string(), "^2.7.1".to_string());

    let mut packages = BTreeMap::new();
    packages.insert(
        "react_ujs@3.3.0".to_string(),
        LockedPackage {
            name: "react_ujs".to_string(),
            version: "3.3.0".to_string(),
            integrity: None,
            dependencies: host_deps,
            dep_path: "react_ujs@3.3.0".to_string(),
            ..Default::default()
        },
    );

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "react_ujs".to_string(),
            dep_path: "react_ujs@3.3.0".to_string(),
            dep_type: DepType::Production,
            specifier: None,
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };

    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true);
    let stats = linker
        .link_all(&project_dir, &graph, &indices)
        .expect("install must succeed despite self-named dep");
    assert_eq!(stats.packages_linked, 1);
    let host_index =
        project_dir.join("node_modules/.aube/react_ujs@3.3.0/node_modules/react_ujs/index.js");
    assert!(host_index.exists(), "host package files must be present");
}

#[test]
fn staged_entries_preserve_scoped_links_and_clean_failed_writes() {
    for global in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (store, indices) = setup_store_with_files(dir.path());
        let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, global);
        let root = if global {
            store.virtual_store_dir()
        } else {
            dir.path().join("project/node_modules/.aube")
        };
        let graph = make_graph();
        let mut foo = graph.packages["foo@1.0.0"].clone();
        foo.dependencies.clear();
        foo.dependencies.insert("@scope/bar".into(), "2.0.0".into());
        let mut bar = graph.packages["bar@2.0.0"].clone();
        bar.name = "@scope/bar".into();
        bar.dep_path = "@scope/bar@2.0.0".into();
        let place = |pkg: &LockedPackage, index: &PackageIndex| {
            let mut stats = LinkStats::default();
            if global {
                linker.ensure_in_virtual_store(&pkg.dep_path, pkg, index, &mut stats, None)
            } else {
                linker.ensure_in_aube_dir(&root, &pkg.dep_path, pkg, index, &mut stats, None)
            }
        };
        place(&foo, &indices["foo@1.0.0"]).unwrap();
        place(&bar, &indices["bar@2.0.0"]).unwrap();
        let foo_entry = if global {
            linker.virtual_store_subdir(&foo.dep_path)
        } else {
            linker.aube_dir_entry_name(&foo.dep_path)
        };
        assert_eq!(
            std::fs::read_to_string(
                root.join(foo_entry)
                    .join("node_modules/@scope/bar/index.js")
            )
            .unwrap(),
            "module.exports = 'bar';"
        );

        let mut broken = foo.clone();
        broken.name = "broken".into();
        broken.dep_path = "broken@1.0.0".into();
        let mut index = indices["foo@1.0.0"].clone();
        index.get_mut("index.js").unwrap().store_path = dir.path().join("missing-store-file");
        assert!(matches!(
            place(&broken, &index),
            Err(Error::MissingStoreFile { .. })
        ));
        let broken_entry = if global {
            linker.virtual_store_subdir(&broken.dep_path)
        } else {
            linker.aube_dir_entry_name(&broken.dep_path)
        };
        assert!(!root.join(broken_entry).exists());
        assert!(std::fs::read_dir(&root).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".tmp-")
        }));
    }
}

#[test]
fn test_ensure_in_aube_dir_handles_concurrent_same_dep_path() {
    const THREADS: usize = 16;

    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    let aube_dir = project_dir.join("node_modules/.aube");
    std::fs::create_dir_all(&aube_dir).unwrap();

    let store = Store::at(dir.path().join("store/files"));
    let mut index = PackageIndex::default();
    let pkg_json = store
        .import_bytes(b"{\"name\":\"debug\",\"version\":\"4.4.0\"}", false)
        .unwrap();
    index.insert("package.json".to_string(), pkg_json);
    for i in 0..128 {
        let stored = store
            .import_bytes(format!("module.exports = {i};").as_bytes(), false)
            .unwrap();
        index.insert(format!("files/{i}.js"), stored);
    }

    let pkg = LockedPackage {
        name: "debug".to_string(),
        version: "4.4.0".to_string(),
        integrity: None,
        dependencies: BTreeMap::new(),
        dep_path: "debug@4.4.0".to_string(),
        ..Default::default()
    };

    let linker = std::sync::Arc::new(Linker::new_with_gvs(&store, LinkStrategy::Copy, false));
    let index = std::sync::Arc::new(index);
    let pkg = std::sync::Arc::new(pkg);
    let aube_dir = std::sync::Arc::new(aube_dir);
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(THREADS));

    let handles: Vec<_> = (0..THREADS)
        .map(|_| {
            let linker = linker.clone();
            let index = index.clone();
            let pkg = pkg.clone();
            let aube_dir = aube_dir.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                let mut stats = LinkStats::default();
                linker
                    .ensure_in_aube_dir(&aube_dir, "debug@4.4.0", &pkg, &index, &mut stats, None)
                    .expect("duplicate materialization should be idempotent");
                stats
            })
        })
        .collect();

    let stats = handles.into_iter().map(|h| h.join().unwrap()).fold(
        LinkStats::default(),
        |mut total, stats| {
            total.packages_linked += stats.packages_linked;
            total.packages_cached += stats.packages_cached;
            total.files_linked += stats.files_linked;
            total
        },
    );

    assert_eq!(stats.packages_linked, 1);
    assert_eq!(stats.packages_cached, THREADS - 1);
    assert_eq!(stats.files_linked, index.len());
    assert!(
        aube_dir
            .join("debug@4.4.0/node_modules/debug/files/127.js")
            .exists(),
        "winning materialization must be usable"
    );
    assert!(
        std::fs::read_dir(aube_dir.as_ref())
            .unwrap()
            .all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".tmp-")),
        "losing staging directories must be cleaned up"
    );
}

#[test]
fn test_link_all_creates_pnpm_virtual_store() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true);
    let graph = make_graph();

    let stats = linker.link_all(&project_dir, &graph, &indices).unwrap();

    // .aube virtual store should exist
    assert!(project_dir.join("node_modules/.aube").exists());

    // .aube/foo@1.0.0 should be a symlink to the global virtual store
    let aube_foo = project_dir.join("node_modules/.aube/foo@1.0.0");
    assert!(aube_foo.symlink_metadata().unwrap().is_symlink());

    // foo@1.0.0 content should be accessible through the symlink
    let foo_in_pnpm = project_dir.join("node_modules/.aube/foo@1.0.0/node_modules/foo/index.js");
    assert!(foo_in_pnpm.exists());
    assert_eq!(
        std::fs::read_to_string(&foo_in_pnpm).unwrap(),
        "module.exports = 'foo';"
    );

    // bar@2.0.0 should also be accessible
    let bar_in_pnpm = project_dir.join("node_modules/.aube/bar@2.0.0/node_modules/bar/index.js");
    assert!(bar_in_pnpm.exists());

    assert_eq!(stats.packages_linked, 2);
    assert!(stats.files_linked >= 3); // foo has 2 files, bar has 1
}

#[test]
fn force_relink_restores_deleted_files_in_both_virtual_store_modes() {
    for global in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path().join("project");
        std::fs::create_dir_all(&project_dir).unwrap();

        let (store, indices) = setup_store_with_files(dir.path());
        let graph = make_graph();
        Linker::new_with_gvs(&store, LinkStrategy::Copy, global)
            .link_all(&project_dir, &graph, &indices)
            .unwrap();

        let foo_index = project_dir.join("node_modules/foo/index.js");
        std::fs::remove_file(&foo_index).unwrap();

        Linker::new_with_gvs(&store, LinkStrategy::Copy, global)
            .link_all(&project_dir, &graph, &indices)
            .unwrap();
        assert!(
            !foo_index.exists(),
            "a plain relink trusts the existing entry (global={global})"
        );

        let stats = Linker::new_with_gvs(&store, LinkStrategy::Copy, global)
            .with_force(true)
            .link_all(&project_dir, &graph, &indices)
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&foo_index).unwrap(),
            "module.exports = 'foo';",
            "force restores the deleted file (global={global})"
        );
        assert_eq!(stats.packages_linked, 2, "global={global}");
        assert!(
            project_dir
                .join("node_modules/.aube/foo@1.0.0/node_modules/bar")
                .exists(),
            "sibling dependency link survives the rebuild (global={global})"
        );
        let leftovers = std::fs::read_dir(store.virtual_store_dir())
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".tmp-"))
            .count();
        assert_eq!(
            leftovers, 0,
            "no staging dirs left behind (global={global})"
        );
    }
}

#[test]
fn gvs_link_replaces_a_real_directory_at_a_virtual_store_entry() {
    // Copying a project in a way that follows links (Windows Explorer,
    // `cp -rL`) leaves real directories where the `.aube/<dep_path>` links
    // into the shared store belong. The next install must replace them
    // instead of failing to create the link over a non-empty directory.
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();
    let (store, indices) = setup_store_with_files(dir.path());
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true);
    let graph = make_graph();
    linker.link_all(&project_dir, &graph, &indices).unwrap();

    let entry = project_dir.join("node_modules/.aube/foo@1.0.0");
    std::fs::remove_dir(&entry)
        .or_else(|_| std::fs::remove_file(&entry))
        .unwrap();
    std::fs::create_dir_all(entry.join("node_modules/foo")).unwrap();
    std::fs::write(entry.join("node_modules/foo/index.js"), "stale copy").unwrap();

    linker.link_all(&project_dir, &graph, &indices).unwrap();

    assert!(entry.symlink_metadata().unwrap().is_symlink());
    assert_eq!(
        std::fs::read_to_string(entry.join("node_modules/foo/index.js")).unwrap(),
        "module.exports = 'foo';"
    );
}

#[test]
fn gvs_workspace_link_replaces_a_real_directory_at_a_virtual_store_entry() {
    // `link_workspace` clears stale entries on its own path; cover it too.
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(project_dir.join("packages/app")).unwrap();
    let (store, indices) = setup_store_with_files(dir.path());
    let mut graph = make_graph();
    graph.importers.insert(
        "packages/app".to_string(),
        vec![DirectDep {
            name: "foo".to_string(),
            dep_path: "foo@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: None,
        }],
    );
    let workspace_dirs = BTreeMap::new();
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true);
    linker
        .link_workspace(&project_dir, &graph, &indices, &workspace_dirs)
        .unwrap();

    let entry = project_dir.join("node_modules/.aube/foo@1.0.0");
    std::fs::remove_dir(&entry)
        .or_else(|_| std::fs::remove_file(&entry))
        .unwrap();
    std::fs::create_dir_all(entry.join("node_modules/foo")).unwrap();
    std::fs::write(entry.join("node_modules/foo/index.js"), "stale copy").unwrap();

    linker
        .link_workspace(&project_dir, &graph, &indices, &workspace_dirs)
        .unwrap();

    assert!(entry.symlink_metadata().unwrap().is_symlink());
    assert_eq!(
        std::fs::read_to_string(entry.join("node_modules/foo/index.js")).unwrap(),
        "module.exports = 'foo';"
    );
}

#[test]
fn gvs_link_replacing_a_stale_entry_link_keeps_its_target() {
    // Removing a stale `.aube/<dep_path>` link must drop only the link, never
    // the directory it points at (which may be another shared-store entry).
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();
    let (store, indices) = setup_store_with_files(dir.path());
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true);
    let graph = make_graph();
    linker.link_all(&project_dir, &graph, &indices).unwrap();

    let decoy = dir.path().join("decoy");
    std::fs::create_dir_all(decoy.join("node_modules/foo")).unwrap();
    std::fs::write(decoy.join("node_modules/foo/keep.js"), "keep").unwrap();
    let entry = project_dir.join("node_modules/.aube/foo@1.0.0");
    std::fs::remove_dir(&entry)
        .or_else(|_| std::fs::remove_file(&entry))
        .unwrap();
    crate::sys::create_dir_link(&decoy, &entry).unwrap();

    linker.link_all(&project_dir, &graph, &indices).unwrap();

    assert_eq!(
        std::fs::read_to_string(decoy.join("node_modules/foo/keep.js")).unwrap(),
        "keep",
        "the stale link's target must survive"
    );
    assert_eq!(
        std::fs::read_to_string(entry.join("node_modules/foo/index.js")).unwrap(),
        "module.exports = 'foo';"
    );
}

#[test]
fn selected_package_materializes_locally_while_dependencies_keep_using_gvs() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let graph = make_graph();
    Linker::new_with_gvs(&store, LinkStrategy::Copy, true)
        .link_all(&project_dir, &graph, &indices)
        .unwrap();
    let initial_foo = project_dir.join("node_modules/.aube/foo@1.0.0");
    assert!(
        std::fs::read_link(&initial_foo).is_ok(),
        "fixture should start with an existing GVS symlink"
    );

    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true)
        .with_project_local_dep_paths(["foo@1.0.0".to_string()])
        .with_precomputed_project_local_dep_paths(std::sync::Arc::new(
            project_local_dependency_closure(&graph),
        ));
    linker.link_all(&project_dir, &graph, &indices).unwrap();

    let aube_dir = project_dir.join("node_modules/.aube");
    let foo = aube_dir.join("foo@1.0.0");
    let bar = aube_dir.join("bar@2.0.0");
    assert!(foo.is_dir());
    assert!(
        std::fs::read_link(&foo).is_err(),
        "selected package must be a real project-local directory"
    );
    assert!(
        std::fs::read_link(&bar).is_ok(),
        "unselected dependency must remain linked to the GVS"
    );
    assert_eq!(
        std::fs::read_to_string(foo.join("node_modules/foo/index.js")).unwrap(),
        "module.exports = 'foo';"
    );

    let second = linker.link_all(&project_dir, &graph, &indices).unwrap();
    assert_eq!(second.packages_linked, 0);
    assert_eq!(second.packages_cached, 2);
}

#[cfg(windows)]
#[test]
fn dedupe_reports_a_member_link_it_cannot_remove() {
    // A member entry the linker dedupes must go, or it shadows the root's
    // link while install state only tracks the root's. A file held open
    // without delete sharing keeps it from being removed.
    use std::os::windows::fs::OpenOptionsExt;
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    let stale = project_dir.join("packages/app/node_modules/foo");
    std::fs::create_dir_all(&stale).unwrap();
    let (store, indices) = setup_store_with_files(dir.path());
    let mut graph = make_graph();
    graph.importers.insert(
        "packages/app".to_string(),
        vec![DirectDep {
            name: "foo".to_string(),
            dep_path: "foo@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: None,
        }],
    );
    let _held = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .share_mode(0)
        .open(stale.join("index.js"))
        .unwrap();

    let result = Linker::new(&store, LinkStrategy::Copy)
        .with_dedupe_direct_deps(true)
        .link_workspace(&project_dir, &graph, &indices, &BTreeMap::new());

    assert!(stale.exists(), "the held entry should have survived");
    assert!(result.is_err(), "surviving stale link must fail the link");
}

#[test]
fn link_all_links_dependencies_of_physical_file_link_importers() {
    for node_linker in [NodeLinker::Isolated, NodeLinker::Hoisted] {
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path().join("project");
        std::fs::create_dir_all(project_dir.join("vendor/host")).unwrap();

        let (store, indices) = setup_store_with_files(dir.path());
        let mut graph = make_graph();
        graph.importers.insert(".".to_string(), Vec::new());
        graph.importers.insert(
            "vendor/host".to_string(),
            vec![DirectDep {
                name: "bar".to_string(),
                dep_path: "bar@2.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: None,
            }],
        );
        Linker::new(&store, LinkStrategy::Copy)
            .with_node_linker(node_linker)
            .link_all(&project_dir, &graph, &indices)
            .unwrap();

        // Hoisted may place the dependency at the root, which the linked
        // directory still resolves through its parent `node_modules`.
        assert!(
            ["vendor/host/node_modules/bar", "node_modules/bar"]
                .iter()
                .any(|path| project_dir.join(path).join("index.js").exists()),
            "{node_linker:?}: the linked directory must reach its own dependency"
        );
    }
}

#[test]
fn refused_publish_gate_leaves_node_modules_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    let nm = project_dir.join("node_modules");
    std::fs::create_dir_all(&nm).unwrap();
    std::fs::write(nm.join("stale-file.txt"), "old").unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let graph = make_graph();
    let error = Linker::new(&store, LinkStrategy::Copy)
        .with_publish_gate(|| false)
        .link_all(&project_dir, &graph, &indices)
        .unwrap_err();

    assert!(matches!(error, Error::PublishWithheld));
    // The sweep of stale top-level entries waits for the gate.
    assert!(nm.join("stale-file.txt").exists());
    assert!(!nm.join("foo").exists());
    assert!(!nm.join(".bin").exists());
    // The virtual store was populated, but nothing points at it.
    assert!(
        nm.join(".aube/foo@1.0.0/node_modules/foo/index.js")
            .exists()
    );
}

#[test]
fn publish_gate_runs_once_before_anything_is_visible() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let graph = make_graph();
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let foo_top = project_dir.join("node_modules/foo");
    let linker = Linker::new(&store, LinkStrategy::Copy).with_publish_gate({
        let calls = calls.clone();
        let foo_top = foo_top.clone();
        move || {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            !foo_top.exists()
        }
    });
    linker.link_all(&project_dir, &graph, &indices).unwrap();

    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(foo_top.join("index.js").exists());
    assert!(linker.take_publish_gate().is_none());
}

#[test]
fn refused_publish_gate_stops_the_workspace_linker_too() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(project_dir.join("vendor/host")).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let mut graph = make_graph();
    graph
        .importers
        .insert("vendor/host".to_string(), Vec::new());
    let error = Linker::new(&store, LinkStrategy::Copy)
        .with_publish_gate(|| false)
        .link_all(&project_dir, &graph, &indices)
        .unwrap_err();

    assert!(matches!(error, Error::PublishWithheld));
    assert!(!project_dir.join("node_modules/foo").exists());
}

#[test]
fn link_all_sweeps_stale_tmp_dirs_when_delegating_to_the_workspace_linker() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(project_dir.join("vendor/host")).unwrap();
    let stale = project_dir.join("node_modules/.aube/.tmp-1-0");
    std::fs::create_dir_all(&stale).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let mut graph = make_graph();
    graph
        .importers
        .insert("vendor/host".to_string(), Vec::new());
    Linker::new(&store, LinkStrategy::Copy)
        .link_all(&project_dir, &graph, &indices)
        .unwrap();

    assert!(!stale.exists());
}

#[test]
fn virtual_store_only_sweeps_visible_links_of_physical_file_link_importers() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(project_dir.join("vendor/host")).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let mut graph = make_graph();
    graph.importers.insert(
        "vendor/host".to_string(),
        vec![DirectDep {
            name: "bar".to_string(),
            dep_path: "bar@2.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: None,
        }],
    );
    let host_bar = project_dir.join("vendor/host/node_modules/bar");
    Linker::new(&store, LinkStrategy::Copy)
        .link_all(&project_dir, &graph, &indices)
        .unwrap();
    assert!(host_bar.join("index.js").exists());

    Linker::new(&store, LinkStrategy::Copy)
        .with_virtual_store_only(true)
        .link_all(&project_dir, &graph, &indices)
        .unwrap();
    assert!(!host_bar.exists());
}

#[test]
fn workspace_selected_package_materializes_locally_while_dependencies_use_gvs() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(project_dir.join("packages/app")).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let mut graph = make_graph();
    graph.importers.insert(
        "packages/app".to_string(),
        vec![DirectDep {
            name: "foo".to_string(),
            dep_path: "foo@1.0.0".to_string(),
            dep_type: DepType::Dev,
            specifier: None,
        }],
    );
    let workspace_dirs = BTreeMap::new();
    Linker::new_with_gvs(&store, LinkStrategy::Copy, true)
        .link_workspace(&project_dir, &graph, &indices, &workspace_dirs)
        .unwrap();
    let aube_dir = project_dir.join("node_modules/.aube");
    assert!(std::fs::read_link(aube_dir.join("foo@1.0.0")).is_ok());

    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true)
        .with_project_local_dep_paths(["foo@1.0.0".to_string()]);
    linker
        .link_workspace(&project_dir, &graph, &indices, &workspace_dirs)
        .unwrap();

    let foo = aube_dir.join("foo@1.0.0");
    let bar = aube_dir.join("bar@2.0.0");
    assert!(foo.is_dir());
    assert!(
        std::fs::read_link(&foo).is_err(),
        "selected workspace package must be project-local"
    );
    assert!(
        std::fs::read_link(&bar).is_ok(),
        "unselected workspace dependency must stay in the GVS"
    );
    assert!(
        project_dir
            .join("packages/app/node_modules/foo/index.js")
            .exists()
    );

    let second = linker
        .link_workspace(&project_dir, &graph, &indices, &workspace_dirs)
        .unwrap();
    assert_eq!(second.packages_linked, 0);
    assert_eq!(second.packages_cached, 2);
}

#[test]
fn test_link_file_fresh_reports_missing_cas_shard_and_invalidates_cache() {
    // Reproduces aubepkg/aube#393: a partially corrupt CAS leaves the
    // cached package index pointing at a missing shard. Materialize
    // must distinguish "source CAS file missing" from a generic ENOENT
    // and drop the stale index JSON so the next install re-imports
    // the tarball.
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    // Persist foo's index so invalidate_cached_index has something
    // to remove. Real installs save indices via the fetch path.
    let foo_index = indices.get("foo@1.0.0").unwrap();
    store.save_index("foo", "1.0.0", None, foo_index).unwrap();
    let cached_path = store.index_dir().join("foo@1.0.0.json");
    assert!(
        cached_path.exists(),
        "test setup: index cache must be written"
    );

    // Delete the CAS shard for foo's package.json (matches the
    // failure mode in #393 where one shard is missing while others
    // remain).
    let pkgjson_store_path = foo_index.get("package.json").unwrap().store_path.clone();
    std::fs::remove_file(&pkgjson_store_path).unwrap();

    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true);
    let graph = make_graph();
    let err = linker
        .link_all(&project_dir, &graph, &indices)
        .expect_err("link must fail when a referenced CAS shard is gone");
    assert!(
        matches!(&err, Error::MissingStoreFile { rel_path, .. } if rel_path == "package.json"),
        "expected MissingStoreFile {{ rel_path: \"package.json\" }}, got {err:?}"
    );

    // Side effect: cached index dropped, so the next install will
    // miss load_index and re-fetch instead of looping on the same
    // dead shard reference.
    assert!(
        !cached_path.exists(),
        "stale index cache must be invalidated on MissingStoreFile"
    );
}

#[test]
#[cfg(unix)]
fn test_link_file_fresh_hardlink_short_circuits_when_source_missing() {
    // Hardlink path used to silently fall through to `std::fs::copy`
    // on ENOENT and emit a misleading "hardlink failed, falling back
    // to copy" trace, even though the real cause was the source
    // shard going missing. Short-circuit returns MissingStoreFile
    // directly so traces stay accurate.
    let dir = tempfile::tempdir().unwrap();
    let store = Store::at(dir.path().join("store/files"));
    let stored = store.import_bytes(b"hello", false).unwrap();
    // Capture the path before we move `stored` into link_file_fresh.
    let store_path = stored.store_path.clone();
    std::fs::remove_file(&store_path).unwrap();

    let dst_dir = dir.path().join("dst");
    std::fs::create_dir_all(&dst_dir).unwrap();
    let dst = dst_dir.join("hello.txt");

    let linker = Linker::new_with_gvs(&store, LinkStrategy::Hardlink, true);
    let err = linker
        .link_file_fresh(&stored, "hello.txt", &dst, None)
        .expect_err("source missing must fail");
    assert!(
        matches!(
            &err,
            Error::MissingStoreFile { store_path: p, rel_path } if p == &store_path && rel_path == "hello.txt"
        ),
        "expected MissingStoreFile from Hardlink branch, got {err:?}"
    );
}

/// RAII guard that serializes `FORCE_REFLINK_FAILURE` across the parallel
/// test runner and always restores the flag — even if the body panics.
///
/// `FORCE_REFLINK_FAILURE` is a process-wide `AtomicBool`, so two reflink
/// fallback tests running concurrently could otherwise observe each other's
/// `store(false)` mid-`link_file_fresh` (a reflink-capable FS would then take
/// the real clonefile path and skew the inode assertion), and a bare manual
/// reset would leak the `true` state to the next test on a panic. Holding the
/// `Mutex` for the whole forced-failure window mutually excludes the tests; the
/// `Drop` impl makes the reset panic-safe.
#[cfg(unix)]
struct ForcedReflinkFailure {
    _guard: std::sync::MutexGuard<'static, ()>,
}

#[cfg(unix)]
impl ForcedReflinkFailure {
    fn engage() -> Self {
        use std::sync::atomic::Ordering;
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        // Recover from a poisoned lock: a prior test panicking inside the guard
        // is exactly the case this exists for, and the `Drop` reset still ran.
        let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::materialize::FORCE_REFLINK_FAILURE.store(true, Ordering::Relaxed);
        Self { _guard: guard }
    }
}

#[cfg(unix)]
impl Drop for ForcedReflinkFailure {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering;
        crate::materialize::FORCE_REFLINK_FAILURE.store(false, Ordering::Relaxed);
    }
}

/// Materialize one file under `strategy` with the reflink attempt forced
/// to fail, then report whether the result is a hardlink (same inode as
/// the source) or a copy (distinct inode). Isolates the clonefile-failure
/// fallback so the split between `ReflinkAuto` and explicit `Reflink` is
/// observable on any filesystem, including reflink-capable APFS/btrfs CI.
#[cfg(unix)]
fn realized_inode_matches_source_on_reflink_failure(strategy: LinkStrategy, size: usize) -> bool {
    use std::os::unix::fs::MetadataExt;

    let dir = tempfile::tempdir().unwrap();
    let store = Store::at(dir.path().join("store/files"));
    let content = vec![b'x'; size];
    let stored = store.import_bytes(&content, false).unwrap();
    let store_path = stored.store_path.clone();

    let dst_dir = dir.path().join("dst");
    std::fs::create_dir_all(&dst_dir).unwrap();
    let dst = dst_dir.join("payload.bin");

    let linker = Linker::new_with_gvs(&store, strategy, true);
    let result = {
        // Hold the guard across the materialize so a sibling test can't flip
        // the global flag mid-call; the flag is restored on drop, panic-safe.
        let _forced = ForcedReflinkFailure::engage();
        linker.link_file_fresh(&stored, "payload.bin", &dst, None)
    };
    result.expect("a reflink strategy must still materialize the file via its fallback");

    // Data integrity holds whichever fallback fired.
    assert_eq!(std::fs::read(&dst).unwrap(), content);

    std::fs::metadata(&store_path).unwrap().ino() == std::fs::metadata(&dst).unwrap().ino()
}

#[test]
#[cfg(unix)]
fn test_reflink_auto_preserves_platform_and_size_fallback() {
    for size in [64, 16 * 1024, 16 * 1024 + 1, 32 * 1024] {
        let expect_hardlink = !(cfg!(target_os = "macos") && size <= 16 * 1024);
        assert_eq!(
            realized_inode_matches_source_on_reflink_failure(LinkStrategy::ReflinkAuto, size),
            expect_hardlink,
            "unexpected ReflinkAuto fallback for {size} bytes"
        );
    }
}

#[test]
#[cfg(unix)]
fn test_explicit_reflink_falls_back_to_copy_not_hardlink() {
    // Explicit `clone` / `clone-or-copy` map to `Reflink`, whose
    // documented contract is reflink with a plain *copy* fallback. They
    // must NOT take the auto-only hardlink step on a clonefile failure —
    // the result is a distinct inode (copy), never the source's inode.
    for size in [64, 32 * 1024] {
        assert!(
            !realized_inode_matches_source_on_reflink_failure(LinkStrategy::Reflink, size),
            "explicit Reflink must fall back to a copy (distinct inode), not a hardlink"
        );
    }
}

#[test]
#[cfg(unix)]
fn small_reflink_preserves_permissions_and_isolates_writes() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let mut strategies = vec![LinkStrategy::Reflink];
    if cfg!(target_os = "macos") {
        strategies.push(LinkStrategy::ReflinkAuto);
    }
    for strategy in strategies {
        for force_failure in [false, true] {
            for executable in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let store = Store::at(dir.path().join("store/files"));
                let content = b"original small package file";
                let stored = store.import_bytes(content, executable).unwrap();
                let source_path = stored.store_path.clone();
                let source_mode = std::fs::metadata(&source_path).unwrap().mode();
                let mut index = PackageIndex::default();
                index.insert("installed.js".into(), stored);
                let mut pkg = make_graph().packages.remove("foo@1.0.0").unwrap();
                pkg.dependencies.clear();
                let base = dir.path().join("virtual");
                let linker = Linker::new_with_gvs(&store, strategy, false);
                let _forced = force_failure.then(ForcedReflinkFailure::engage);
                linker
                    .materialize_at(
                        &base.join("foo@1.0.0"),
                        &base,
                        "foo@1.0.0",
                        &pkg,
                        &index,
                        &mut LinkStats::default(),
                        false,
                        None,
                    )
                    .unwrap();
                let dst = base.join("foo@1.0.0/node_modules/foo/installed.js");
                let source_metadata = std::fs::metadata(&source_path).unwrap();
                let target_metadata = std::fs::metadata(&dst).unwrap();
                assert_ne!(source_metadata.ino(), target_metadata.ino());
                assert_eq!(target_metadata.mode() & 0o111 != 0, executable);
                assert_eq!(source_metadata.mode(), source_mode);
                assert_eq!(std::fs::read(&dst).unwrap(), content);
                std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o644)).unwrap();
                std::fs::write(&dst, vec![b'y'; content.len()]).unwrap();
                assert_eq!(std::fs::read(&source_path).unwrap(), content);
            }
        }
    }
}

#[test]
fn test_link_all_creates_top_level_entries() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let linker = Linker::new(&store, LinkStrategy::Copy);
    let graph = make_graph();

    let stats = linker.link_all(&project_dir, &graph, &indices).unwrap();

    // Top-level foo/ should exist (it's a direct dep)
    let foo_top = project_dir.join("node_modules/foo/index.js");
    assert!(foo_top.exists());
    assert_eq!(
        std::fs::read_to_string(&foo_top).unwrap(),
        "module.exports = 'foo';"
    );

    // bar should NOT be top-level (it's only a transitive dep)
    let bar_top = project_dir.join("node_modules/bar/index.js");
    assert!(!bar_top.exists());

    assert_eq!(stats.top_level_linked, 1);
}

#[test]
fn test_link_all_transitive_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let linker = Linker::new(&store, LinkStrategy::Copy);
    let graph = make_graph();

    linker.link_all(&project_dir, &graph, &indices).unwrap();

    // foo's node_modules/bar should be a symlink (inside the global virtual store)
    // The path resolves through the .aube symlink into the global store
    let bar_symlink = project_dir.join("node_modules/.aube/foo@1.0.0/node_modules/bar");
    assert!(bar_symlink.symlink_metadata().unwrap().is_symlink());
}

#[test]
fn test_link_all_cleans_existing_node_modules() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    let nm = project_dir.join("node_modules");
    std::fs::create_dir_all(&nm).unwrap();
    std::fs::write(nm.join("stale-file.txt"), "old").unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let linker = Linker::new(&store, LinkStrategy::Copy);
    let graph = make_graph();

    linker.link_all(&project_dir, &graph, &indices).unwrap();

    // Old file should be gone
    assert!(!nm.join("stale-file.txt").exists());
    // New structure should exist
    assert!(nm.join(".aube").exists());
}

#[test]
fn test_link_all_nested_node_modules_for_direct_deps() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let linker = Linker::new(&store, LinkStrategy::Copy);
    let graph = make_graph();

    linker.link_all(&project_dir, &graph, &indices).unwrap();

    // foo is a direct dep with bar as a transitive dep.
    // The top-level node_modules/foo is a symlink to .aube/foo@1.0.0/node_modules/foo,
    // and bar lives as a sibling at .aube/foo@1.0.0/node_modules/bar (also a symlink
    // pointing to .aube/bar@2.0.0/node_modules/bar). Node's directory walk from inside
    // foo finds bar this way without aube creating any nested node_modules.
    let foo_link = project_dir.join("node_modules/foo");
    assert!(foo_link.symlink_metadata().unwrap().is_symlink());
    let bar_sibling = project_dir.join("node_modules/.aube/foo@1.0.0/node_modules/bar");
    assert!(bar_sibling.symlink_metadata().unwrap().is_symlink());
}

#[test]
fn test_global_virtual_store_is_populated() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let virtual_store = store.virtual_store_dir();
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true);
    let graph = make_graph();

    linker.link_all(&project_dir, &graph, &indices).unwrap();

    // Global virtual store should contain materialized packages
    let foo_global = virtual_store.join("foo@1.0.0/node_modules/foo/index.js");
    assert!(foo_global.exists());
    assert_eq!(
        std::fs::read_to_string(&foo_global).unwrap(),
        "module.exports = 'foo';"
    );

    let bar_global = virtual_store.join("bar@2.0.0/node_modules/bar/index.js");
    assert!(bar_global.exists());
}

#[test]
fn warm_link_repairs_stale_global_virtual_store_dependency_link() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let virtual_store = store.virtual_store_dir();
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true);
    let graph = make_graph();
    linker.link_all(&project_dir, &graph, &indices).unwrap();

    let nested_bar = virtual_store.join("foo@1.0.0/node_modules/bar");
    let stale_bar = virtual_store.join("bar@2.0.0-stale/node_modules/bar");
    std::fs::create_dir_all(&stale_bar).unwrap();
    crate::sweep::try_remove_entry(&nested_bar);
    crate::sys::create_dir_link(&stale_bar, &nested_bar).unwrap();
    assert_eq!(
        std::fs::canonicalize(&nested_bar).unwrap(),
        std::fs::canonicalize(&stale_bar).unwrap()
    );

    linker.link_all(&project_dir, &graph, &indices).unwrap();

    let expected_bar = virtual_store.join("bar@2.0.0/node_modules/bar");
    assert_eq!(
        std::fs::canonicalize(&nested_bar).unwrap(),
        std::fs::canonicalize(&expected_bar).unwrap(),
        "a cached parent entry must reconcile its nested dependency identity"
    );
}

#[test]
fn cached_entry_repair_rejects_dependency_path_escape() {
    let dir = tempfile::tempdir().unwrap();
    let (store, _) = setup_store_with_files(dir.path());
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true);
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let sentinel = outside.join("sentinel");
    std::fs::write(&sentinel, "keep").unwrap();
    let mut pkg = make_graph().packages.remove("foo@1.0.0").unwrap();
    pkg.dependencies =
        BTreeMap::from([(outside.to_string_lossy().into_owned(), "1.0.0".to_string())]);

    assert!(
        linker
            .reconcile_virtual_store_entry("foo@1.0.0", &pkg, None)
            .is_err()
    );
    assert_eq!(std::fs::read_to_string(sentinel).unwrap(), "keep");
}

#[test]
fn test_hidden_hoist_reconciles_on_relink() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let (store, mut indices) = setup_store_with_files(dir.path());
    let mut graph = make_graph();
    // Root direct deps never enter the hidden hoist, so drop the importer
    // to keep `foo` eligible.
    graph.importers.clear();
    // A scoped package exercises the `@scope/` directories created ahead
    // of the parallel pass; `Bar` collides with `bar` by case and takes
    // the serial pass.
    for (dep_path, name) in [("@scope/baz@1.0.0", "@scope/baz"), ("Bar@1.0.0", "Bar")] {
        let stored = store
            .import_bytes(format!("module.exports = '{name}';").as_bytes(), false)
            .unwrap();
        let mut index = PackageIndex::default();
        index.insert("index.js".to_string(), stored);
        indices.insert(dep_path.to_string(), index);
        graph.packages.insert(
            dep_path.to_string(),
            LockedPackage {
                name: name.to_string(),
                version: "1.0.0".to_string(),
                dep_path: dep_path.to_string(),
                ..Default::default()
            },
        );
    }
    let linker = Linker::new(&store, LinkStrategy::Copy);
    let hidden = project_dir.join("node_modules/.aube/node_modules");

    linker.link_all(&project_dir, &graph, &indices).unwrap();
    #[cfg(unix)]
    let original_foo_inode = {
        use std::os::unix::fs::MetadataExt;
        std::fs::symlink_metadata(hidden.join("foo")).unwrap().ino()
    };
    // A stray entry from an earlier graph must not survive reconciliation.
    std::fs::write(hidden.join("gone"), "").unwrap();
    linker.link_all(&project_dir, &graph, &indices).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            std::fs::symlink_metadata(hidden.join("foo")).unwrap().ino(),
            original_foo_inode,
            "an unchanged hidden-hoist link should survive a repeat install"
        );
    }

    for name in ["foo", "bar", "@scope/baz", "Bar"] {
        let link = hidden.join(name);
        assert!(link.symlink_metadata().unwrap().is_symlink(), "{name}");
        assert!(link.join("index.js").exists(), "{name} resolves");
    }
    assert_eq!(
        std::fs::read_to_string(hidden.join("@scope/baz/index.js")).unwrap(),
        "module.exports = '@scope/baz';"
    );
    // `Bar@1.0.0` sorts before `bar@2.0.0`, so `bar` is linked last: it
    // wins the shared path on a case-insensitive filesystem, and each name
    // keeps its own package where case is significant.
    assert_eq!(
        std::fs::read_to_string(hidden.join("bar/index.js")).unwrap(),
        "module.exports = 'bar';"
    );
    if !hidden.join("BAR").exists() {
        assert_eq!(
            std::fs::read_to_string(hidden.join("Bar/index.js")).unwrap(),
            "module.exports = 'Bar';"
        );
    }
    assert!(!hidden.join("gone").exists());

    graph.packages.remove("@scope/baz@1.0.0");
    linker.link_all(&project_dir, &graph, &indices).unwrap();
    assert!(!hidden.join("@scope/baz").exists());

    let old_foo_target = std::fs::read_link(hidden.join("foo")).unwrap();
    assert!(hidden.join(&old_foo_target).exists());
    let new_foo_file = store
        .import_bytes(b"module.exports = 'foo v2';", false)
        .unwrap();
    let mut new_foo_index = PackageIndex::default();
    new_foo_index.insert("index.js".to_string(), new_foo_file);
    indices.insert("foo@2.0.0".to_string(), new_foo_index);
    let mut new_foo = graph.packages.remove("foo@1.0.0").unwrap();
    new_foo.version = "2.0.0".to_string();
    new_foo.dep_path = "foo@2.0.0".to_string();
    graph.packages.insert(new_foo.dep_path.clone(), new_foo);

    linker.link_all(&project_dir, &graph, &indices).unwrap();
    assert!(hidden.join(&old_foo_target).exists());
    assert_ne!(
        std::fs::read_link(hidden.join("foo")).unwrap(),
        old_foo_target
    );
    assert_eq!(
        std::fs::read_to_string(hidden.join("foo/index.js")).unwrap(),
        "module.exports = 'foo v2';"
    );

    // `Bar` and `bar` share one slot on case-insensitive filesystems.
    // Removing the later package's source must leave the earlier live link.
    std::fs::remove_dir_all(project_dir.join("node_modules/.aube/bar@2.0.0/node_modules/bar"))
        .unwrap();
    linker.link_all(&project_dir, &graph, &indices).unwrap();
    assert_eq!(
        std::fs::read_to_string(hidden.join("Bar/index.js")).unwrap(),
        "module.exports = 'Bar';"
    );
}

#[test]
fn hidden_hoist_drops_link_when_package_source_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();
    let (store, indices) = setup_store_with_files(dir.path());
    let linker = Linker::new(&store, LinkStrategy::Copy);
    let mut graph = make_graph();
    // Root direct deps never enter the hidden hoist, so drop the importer
    // to keep `foo` eligible.
    graph.importers.clear();
    linker.link_all(&project_dir, &graph, &indices).unwrap();

    let aube_dir = project_dir.join("node_modules/.aube");
    let hidden_foo = aube_dir.join("node_modules/foo");
    assert!(hidden_foo.exists());
    std::fs::remove_dir_all(aube_dir.join("foo@1.0.0/node_modules/foo")).unwrap();
    linker.link_all(&project_dir, &graph, &indices).unwrap();

    assert!(std::fs::symlink_metadata(hidden_foo).is_err());
    assert!(aube_dir.join("node_modules/bar/index.js").exists());
}

#[cfg(unix)]
#[test]
fn hidden_hoist_replaces_tampered_scope_without_following_it() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();
    let (store, mut indices) = setup_store_with_files(dir.path());
    let mut graph = make_graph();
    let dep_path = "@scope/pkg@1.0.0";
    let stored = store.import_bytes(b"ok", false).unwrap();
    let mut index = PackageIndex::default();
    index.insert("index.js".to_string(), stored);
    indices.insert(dep_path.to_string(), index);
    graph.packages.insert(
        dep_path.to_string(),
        LockedPackage {
            name: "@scope/pkg".to_string(),
            version: "1.0.0".to_string(),
            dep_path: dep_path.to_string(),
            ..Default::default()
        },
    );
    let linker = Linker::new(&store, LinkStrategy::Copy);
    linker.link_all(&project_dir, &graph, &indices).unwrap();

    let hidden = project_dir.join("node_modules/.aube/node_modules");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let sentinel = outside.join("sentinel");
    std::fs::write(&sentinel, "keep").unwrap();
    std::fs::remove_dir_all(hidden.join("@scope")).unwrap();
    std::os::unix::fs::symlink(&outside, hidden.join("@scope")).unwrap();

    linker.link_all(&project_dir, &graph, &indices).unwrap();
    assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "keep");
    assert!(hidden.join("@scope/pkg/index.js").exists());
    assert!(
        !std::fs::symlink_metadata(hidden.join("@scope"))
            .unwrap()
            .file_type()
            .is_symlink()
    );

    std::fs::remove_dir_all(&hidden).unwrap();
    std::os::unix::fs::symlink(&outside, &hidden).unwrap();
    linker.link_all(&project_dir, &graph, &indices).unwrap();
    assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "keep");
    assert!(hidden.join("@scope/pkg/index.js").exists());
    assert!(
        !std::fs::symlink_metadata(&hidden)
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[test]
fn global_virtual_store_has_no_hidden_hoist() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true);
    linker
        .link_all(&project_dir, &make_graph(), &indices)
        .unwrap();

    assert!(
        project_dir
            .join("node_modules/.aube/node_modules/bar")
            .symlink_metadata()
            .unwrap()
            .is_symlink()
    );
    assert!(!store.virtual_store_dir().join("node_modules").exists());
}

#[test]
fn global_virtual_store_install_removes_old_hidden_hoist() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let virtual_store = store.virtual_store_dir();
    // A link another project's install left in the shared tree.
    let other = virtual_store.join("other@1.0.0/node_modules/other");
    std::fs::create_dir_all(&other).unwrap();
    let hidden = virtual_store.join("node_modules");
    std::fs::create_dir_all(&hidden).unwrap();
    sys::create_dir_link(
        &pathdiff::diff_paths(&other, &hidden).unwrap(),
        &hidden.join("other"),
    )
    .unwrap();

    Linker::new_with_gvs(&store, LinkStrategy::Copy, true)
        .link_all(&project_dir, &make_graph(), &indices)
        .unwrap();

    assert!(hidden.symlink_metadata().is_err());
    assert!(other.exists(), "only the link is removed, not its target");
}

#[test]
fn virtual_store_dir_above_the_global_one_gets_no_hidden_hoist() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let aube_dir = store.virtual_store_dir().parent().unwrap().to_path_buf();
    // The hoist an older release left there.
    std::fs::create_dir_all(aube_dir.join("node_modules/other")).unwrap();
    Linker::new_with_gvs(&store, LinkStrategy::Copy, true)
        .with_aube_dir_override(aube_dir.clone())
        .link_all(&project_dir, &make_graph(), &indices)
        .unwrap();

    // Every store package's parent walk passes through this directory.
    assert!(!aube_dir.join("node_modules").exists());
}

#[test]
fn hidden_hoist_cleanup_never_deletes_a_global_store_inside_it() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let aube_dir = dir.path().join("packages");
    let (store, indices) = setup_store_with_files(&aube_dir.join("node_modules"));
    Linker::new_with_gvs(&store, LinkStrategy::Copy, true)
        .with_aube_dir_override(aube_dir.clone())
        .link_all(&project_dir, &make_graph(), &indices)
        .unwrap();

    assert!(
        aube_dir
            .join("foo@1.0.0/node_modules/foo/index.js")
            .exists()
    );
}

#[test]
fn hidden_hoist_cleanup_never_deletes_a_project_store_inside_it() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let aube_dir = store.virtual_store_dir().join("node_modules/project-store");
    Linker::new_with_gvs(&store, LinkStrategy::Copy, true)
        .with_aube_dir_override(aube_dir)
        .link_all(&project_dir, &make_graph(), &indices)
        .unwrap();

    assert!(project_dir.join("node_modules/foo/index.js").exists());
}

#[cfg(unix)]
#[test]
fn shared_hidden_hoist_removal_reports_failure() {
    use crate::sweep::remove_shared_hidden_hoist;
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let hidden = dir.path().join("node_modules");
    assert!(remove_shared_hidden_hoist(&hidden).is_ok());

    std::fs::create_dir_all(&hidden).unwrap();
    std::fs::write(hidden.join("entry"), "").unwrap();
    std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o500)).unwrap();
    // Root ignores the mode bits, so there is no failure to observe.
    let unprivileged = std::fs::write(hidden.join("probe"), "").is_err();
    if unprivileged {
        assert!(remove_shared_hidden_hoist(&hidden).is_err());
    }
    std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(remove_shared_hidden_hoist(&hidden).is_ok());
    assert!(!hidden.exists());
}

#[test]
fn test_second_install_reuses_global_store() {
    let dir = tempfile::tempdir().unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true);
    let graph = make_graph();

    // First install
    let project1 = dir.path().join("project1");
    std::fs::create_dir_all(&project1).unwrap();
    let stats1 = linker.link_all(&project1, &graph, &indices).unwrap();
    assert_eq!(stats1.packages_linked, 2);
    assert_eq!(stats1.packages_cached, 0);

    // Second install with same deps — should reuse global virtual store
    let project2 = dir.path().join("project2");
    std::fs::create_dir_all(&project2).unwrap();
    let stats2 = linker.link_all(&project2, &graph, &indices).unwrap();
    assert_eq!(stats2.packages_linked, 0);
    assert_eq!(stats2.packages_cached, 2);
    assert_eq!(stats2.files_linked, 0); // no CAS linking needed

    // Both projects should work
    let foo1 = project1.join("node_modules/foo/index.js");
    let foo2 = project2.join("node_modules/foo/index.js");
    assert!(foo1.exists());
    assert!(foo2.exists());
    assert_eq!(
        std::fs::read_to_string(&foo1).unwrap(),
        std::fs::read_to_string(&foo2).unwrap()
    );
}

#[test]
fn gvs_shareable_source_dep_without_index_errors_loudly() {
    // A git / remote-tarball dep is keyed in the GVS under a
    // content-addressed path whose hash folds in the dep's content
    // fingerprint. That fingerprint comes from its package index, so
    // under the global virtual store the dep MUST have an index — a
    // missing one would otherwise leave the dep unmaterialized and
    // dangle every dependent's sibling symlink. The loop used to
    // silently `continue`; assert it now fails loudly with a
    // `MissingPackageIndex` diagnostic instead (the registry pass
    // already does, but git/tarball deps have no `load_index` fallback
    // because their indices aren't persisted by coordinate).
    use aube_lockfile::{GitSource, LocalSource};

    let dir = tempfile::tempdir().unwrap();
    let store = Store::at(dir.path().join("store/files"));

    let git = LocalSource::Git(GitSource {
        url: "https://github.com/request/request.git".to_string(),
        committish: None,
        resolved: "0123456789abcdef0123456789abcdef01234567".to_string(),
        integrity: None,
        subpath: None,
    });
    let dep_path = git.dep_path("request");

    let mut packages = BTreeMap::new();
    packages.insert(
        dep_path.clone(),
        LockedPackage {
            name: "request".to_string(),
            version: "2.88.0".to_string(),
            integrity: None,
            dependencies: BTreeMap::new(),
            dep_path: dep_path.clone(),
            local_source: Some(git),
            ..Default::default()
        },
    );
    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "request".to_string(),
            dep_path: dep_path.clone(),
            dep_type: DepType::Production,
            specifier: None,
        }],
    );
    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };

    // Deliberately omit `dep_path` from the indices map — the contract
    // violation the fetch driver normally prevents.
    let indices: BTreeMap<String, aube_store::PackageIndex> = BTreeMap::new();

    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true);
    let err = linker
        .link_all(&project_dir, &graph, &indices)
        .expect_err("a shareable source dep with no index must error, not dangle");
    assert!(
        matches!(err, Error::MissingPackageIndex(ref dp) if dp == &dep_path),
        "expected MissingPackageIndex({dep_path}), got: {err:?}"
    );
}

#[test]
fn warm_link_repairs_stale_shared_source_dependency_link() {
    use aube_lockfile::{GitSource, LocalSource};

    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();
    let (store, mut indices) = setup_store_with_files(dir.path());
    let git = LocalSource::Git(GitSource {
        url: "https://github.com/example/source-parent.git".to_string(),
        committish: None,
        resolved: "0123456789abcdef0123456789abcdef01234567".to_string(),
        integrity: None,
        subpath: None,
    });
    let parent_dep_path = git.dep_path("source-parent");
    let parent_file = store
        .import_bytes(b"module.exports = 'parent';", false)
        .unwrap();
    let mut parent_index = PackageIndex::default();
    parent_index.insert("index.js".to_string(), parent_file);
    indices.insert(parent_dep_path.clone(), parent_index);

    let graph = LockfileGraph {
        importers: BTreeMap::from([(
            ".".to_string(),
            vec![DirectDep {
                name: "source-parent".to_string(),
                dep_path: parent_dep_path.clone(),
                dep_type: DepType::Production,
                specifier: None,
            }],
        )]),
        packages: BTreeMap::from([
            (
                parent_dep_path.clone(),
                LockedPackage {
                    name: "source-parent".to_string(),
                    version: "1.0.0".to_string(),
                    dependencies: BTreeMap::from([("bar".to_string(), "2.0.0".to_string())]),
                    dep_path: parent_dep_path.clone(),
                    local_source: Some(git),
                    ..Default::default()
                },
            ),
            (
                "bar@2.0.0".to_string(),
                LockedPackage {
                    name: "bar".to_string(),
                    version: "2.0.0".to_string(),
                    dep_path: "bar@2.0.0".to_string(),
                    ..Default::default()
                },
            ),
        ]),
        ..Default::default()
    };
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true);
    linker.link_all(&project_dir, &graph, &indices).unwrap();

    let parent_entry = store.virtual_store_dir().join(dep_path_to_filename(
        &parent_dep_path,
        DEFAULT_VIRTUAL_STORE_DIR_MAX_LENGTH,
    ));
    let nested_bar = parent_entry.join("node_modules/bar");
    let stale_bar = store
        .virtual_store_dir()
        .join("bar@2.0.0-stale/node_modules/bar");
    std::fs::create_dir_all(&stale_bar).unwrap();
    crate::sweep::try_remove_entry(&nested_bar);
    crate::sys::create_dir_link(&stale_bar, &nested_bar).unwrap();

    linker.link_all(&project_dir, &graph, &indices).unwrap();

    assert_eq!(
        std::fs::canonicalize(&nested_bar).unwrap(),
        std::fs::canonicalize(store.virtual_store_dir().join("bar@2.0.0/node_modules/bar"))
            .unwrap()
    );
}

/// Regression: a version bump keeps the same top-level name
/// (`foo`) but must repoint `node_modules/foo` at the new
/// `.aube/foo@<new>` entry. The old `.aube/foo@<old>/` is left
/// on disk (no one sweeps the virtual store by name), so a
/// plain `path.exists()` check would see a still-resolving
/// stale symlink and keep it. The target-aware
/// `reconcile_top_level_link` compares the expected target
/// string and rewrites the link.
#[test]
fn test_link_all_repoints_symlink_after_version_bump() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();
    let store = Store::at(dir.path().join("store/files"));

    // Install 1: foo@1.0.0 as the root's direct dep.
    let mut indices_v1 = BTreeMap::new();
    let foo_v1 = store
        .import_bytes(b"module.exports = 'foo@1';", false)
        .unwrap();
    let mut foo_v1_index = PackageIndex::default();
    foo_v1_index.insert("index.js".to_string(), foo_v1);
    indices_v1.insert("foo@1.0.0".to_string(), foo_v1_index);

    let mut graph_v1 = LockfileGraph::default();
    graph_v1.packages.insert(
        "foo@1.0.0".to_string(),
        LockedPackage {
            name: "foo".to_string(),
            version: "1.0.0".to_string(),
            dep_path: "foo@1.0.0".to_string(),
            ..Default::default()
        },
    );
    graph_v1.importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "foo".to_string(),
            dep_path: "foo@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: None,
        }],
    );

    let linker = Linker::new(&store, LinkStrategy::Copy);
    linker
        .link_all(&project_dir, &graph_v1, &indices_v1)
        .unwrap();
    let foo_link = project_dir.join("node_modules/foo");
    assert!(foo_link.symlink_metadata().unwrap().is_symlink());
    assert_eq!(
        std::fs::read_to_string(foo_link.join("index.js")).unwrap(),
        "module.exports = 'foo@1';"
    );

    // Install 2: foo upgraded to 2.0.0. The `.aube/foo@1.0.0/`
    // tree stays on disk (nothing prunes the virtual store by
    // name), so the old `node_modules/foo` symlink still
    // resolves — a naive "does the target exist?" check would
    // keep it.
    let mut indices_v2 = BTreeMap::new();
    let foo_v2 = store
        .import_bytes(b"module.exports = 'foo@2';", false)
        .unwrap();
    let mut foo_v2_index = PackageIndex::default();
    foo_v2_index.insert("index.js".to_string(), foo_v2);
    indices_v2.insert("foo@2.0.0".to_string(), foo_v2_index);

    let mut graph_v2 = LockfileGraph::default();
    graph_v2.packages.insert(
        "foo@2.0.0".to_string(),
        LockedPackage {
            name: "foo".to_string(),
            version: "2.0.0".to_string(),
            dep_path: "foo@2.0.0".to_string(),
            ..Default::default()
        },
    );
    graph_v2.importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "foo".to_string(),
            dep_path: "foo@2.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: None,
        }],
    );
    linker
        .link_all(&project_dir, &graph_v2, &indices_v2)
        .unwrap();

    // The top-level symlink must now resolve to foo@2.0.0's
    // bytes, not foo@1.0.0's.
    assert_eq!(
        std::fs::read_to_string(project_dir.join("node_modules/foo/index.js")).unwrap(),
        "module.exports = 'foo@2';"
    );
}

/// Regression: `shamefully_hoist` hoists transitive deps to the
/// top-level `node_modules/<name>`. When the hoisted version
/// changes between installs (transitive bump), the previous
/// implementation kept the stale symlink because
/// `keep_or_reclaim_broken_symlink` only checked "does target
/// resolve?" and the old `.aube/<old-dep-path>/` was still on
/// disk. `reconcile_top_level_link` + the explicit
/// direct-dep/claimed tracking in `hoist_remaining_into` together
/// fix this.
#[test]
fn test_shamefully_hoist_repoints_after_transitive_version_bump() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();
    let store = Store::at(dir.path().join("store/files"));

    // Install 1: root → bar@1.0.0 → foo@1.0.0 (transitive).
    let foo_v1 = store
        .import_bytes(b"module.exports = 'foo@1';", false)
        .unwrap();
    let mut foo_v1_idx = PackageIndex::default();
    foo_v1_idx.insert("index.js".to_string(), foo_v1);
    let bar_v1 = store
        .import_bytes(b"module.exports = 'bar@1';", false)
        .unwrap();
    let mut bar_v1_idx = PackageIndex::default();
    bar_v1_idx.insert("index.js".to_string(), bar_v1);
    let mut indices_v1 = BTreeMap::new();
    indices_v1.insert("foo@1.0.0".to_string(), foo_v1_idx);
    indices_v1.insert("bar@1.0.0".to_string(), bar_v1_idx);

    let mut graph_v1 = LockfileGraph::default();
    let mut bar_deps_v1 = BTreeMap::new();
    bar_deps_v1.insert("foo".to_string(), "1.0.0".to_string());
    graph_v1.packages.insert(
        "bar@1.0.0".to_string(),
        LockedPackage {
            name: "bar".to_string(),
            version: "1.0.0".to_string(),
            dep_path: "bar@1.0.0".to_string(),
            dependencies: bar_deps_v1,
            ..Default::default()
        },
    );
    graph_v1.packages.insert(
        "foo@1.0.0".to_string(),
        LockedPackage {
            name: "foo".to_string(),
            version: "1.0.0".to_string(),
            dep_path: "foo@1.0.0".to_string(),
            ..Default::default()
        },
    );
    graph_v1.importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "bar".to_string(),
            dep_path: "bar@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: None,
        }],
    );

    let linker = Linker::new(&store, LinkStrategy::Copy).with_shamefully_hoist(true);
    linker
        .link_all(&project_dir, &graph_v1, &indices_v1)
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(project_dir.join("node_modules/foo/index.js")).unwrap(),
        "module.exports = 'foo@1';",
        "install 1 should hoist foo@1.0.0"
    );

    // Install 2: bar@1.0.0 → foo@2.0.0 (transitive bump). The
    // stale `.aube/foo@1.0.0/` tree is still on disk (nothing
    // sweeps the virtual store by name), so the old hoisted
    // symlink would still resolve — the old `exists?` check
    // would silently keep it.
    let foo_v2 = store
        .import_bytes(b"module.exports = 'foo@2';", false)
        .unwrap();
    let mut foo_v2_idx = PackageIndex::default();
    foo_v2_idx.insert("index.js".to_string(), foo_v2);
    let mut indices_v2 = BTreeMap::new();
    // Reuse bar's materialized index from v1.
    let bar_v1_for_v2 = store
        .import_bytes(b"module.exports = 'bar@1';", false)
        .unwrap();
    let mut bar_v1_idx_v2 = PackageIndex::default();
    bar_v1_idx_v2.insert("index.js".to_string(), bar_v1_for_v2);
    indices_v2.insert("bar@1.0.0".to_string(), bar_v1_idx_v2);
    indices_v2.insert("foo@2.0.0".to_string(), foo_v2_idx);

    let mut graph_v2 = LockfileGraph::default();
    let mut bar_deps_v2 = BTreeMap::new();
    bar_deps_v2.insert("foo".to_string(), "2.0.0".to_string());
    graph_v2.packages.insert(
        "bar@1.0.0".to_string(),
        LockedPackage {
            name: "bar".to_string(),
            version: "1.0.0".to_string(),
            dep_path: "bar@1.0.0".to_string(),
            dependencies: bar_deps_v2,
            ..Default::default()
        },
    );
    graph_v2.packages.insert(
        "foo@2.0.0".to_string(),
        LockedPackage {
            name: "foo".to_string(),
            version: "2.0.0".to_string(),
            dep_path: "foo@2.0.0".to_string(),
            ..Default::default()
        },
    );
    graph_v2.importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "bar".to_string(),
            dep_path: "bar@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: None,
        }],
    );

    linker
        .link_all(&project_dir, &graph_v2, &indices_v2)
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(project_dir.join("node_modules/foo/index.js")).unwrap(),
        "module.exports = 'foo@2';",
        "install 2 should repoint the hoisted symlink to foo@2.0.0"
    );
}

// ---------------------------------------------------------------
// `validate_index_key` rejects every shape of index key that
// would make `base.join(key)` escape `base`. Primary defence is
// in `aube-store::import_tarball`; this is the last-chance guard
// before the linker actually writes to disk.
// ---------------------------------------------------------------

#[test]
fn validate_index_key_accepts_normal_keys() {
    validate_index_key("index.js").unwrap();
    validate_index_key("lib/sub/a.js").unwrap();
    validate_index_key("package.json").unwrap();
    validate_index_key("a/b/c/d/e/f.js").unwrap();
}

#[cfg(not(windows))]
#[test]
fn validate_index_key_accepts_posix_colon_filename() {
    validate_index_key("dist/__mocks__/package-json:version.d.ts").unwrap();
}

#[test]
fn validate_index_key_rejects_empty() {
    assert!(matches!(
        validate_index_key(""),
        Err(Error::UnsafeIndexKey(_))
    ));
}

#[test]
fn validate_index_key_rejects_leading_slash() {
    assert!(matches!(
        validate_index_key("/etc/passwd"),
        Err(Error::UnsafeIndexKey(_))
    ));
    assert!(matches!(
        validate_index_key("\\evil"),
        Err(Error::UnsafeIndexKey(_))
    ));
}

#[test]
fn validate_index_key_rejects_parent_dir() {
    assert!(matches!(
        validate_index_key("../../etc/passwd"),
        Err(Error::UnsafeIndexKey(_))
    ));
    assert!(matches!(
        validate_index_key("lib/../../../etc"),
        Err(Error::UnsafeIndexKey(_))
    ));
}

#[test]
fn validate_index_key_rejects_nul_and_backslash() {
    assert!(matches!(
        validate_index_key("lib\0evil"),
        Err(Error::UnsafeIndexKey(_))
    ));
    assert!(matches!(
        validate_index_key("lib\\..\\etc"),
        Err(Error::UnsafeIndexKey(_))
    ));
}

#[cfg(windows)]
#[test]
fn validate_index_key_rejects_windows_drive() {
    assert!(matches!(
        validate_index_key("C:Windows"),
        Err(Error::UnsafeIndexKey(_))
    ));
}

/// The top-level symlink pass runs on a rayon pool, so two tasks can
/// race on the same `node_modules/<name>` path. Losing that race is
/// benign when the winner stored the same target, and must not abort
/// the install with `File exists (os error 17)` — but a path holding a
/// *different* target is a real conflict and still has to surface.
#[test]
fn create_dir_link_idempotent_tolerates_only_an_identical_winner() {
    use crate::sweep::create_dir_link_idempotent;

    let dir = tempfile::tempdir().unwrap();
    let nm = dir.path().join("node_modules");
    std::fs::create_dir_all(nm.join("real")).unwrap();
    std::fs::create_dir_all(nm.join("other")).unwrap();

    // A racing task already created exactly the link we wanted.
    let link = nm.join("pkg");
    crate::sys::create_dir_link(Path::new("real"), &link).unwrap();
    create_dir_link_idempotent(Path::new("real"), &link)
        .expect("identical concurrent link must be treated as success");
    // Compare resolved destinations, not the stored target: Windows
    // creates an NTFS junction here and persists a normalized absolute
    // path, so a verbatim `read_link == "real"` check only holds on
    // unix. Canonicalizing both sides also absorbs the macOS
    // `/var` -> `/private/var` tempdir symlink.
    assert_eq!(
        std::fs::canonicalize(&link).unwrap(),
        std::fs::canonicalize(nm.join("real")).unwrap()
    );

    // A path already occupied by a *different* target is a genuine
    // conflict and must still fail rather than be silently accepted.
    // `reconcile_dir_link` clears the mismatched entry on its way out
    // so a later pass can recreate it, so only the error is asserted.
    let conflict = nm.join("conflict");
    crate::sys::create_dir_link(Path::new("other"), &conflict).unwrap();
    create_dir_link_idempotent(Path::new("real"), &conflict)
        .expect_err("conflicting existing link must surface as an error");
}

#[test]
fn test_large_package_links_every_file_in_parallel() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();
    let (store, mut indices) = setup_store_with_files(dir.path());
    let foo = indices.get_mut("foo@1.0.0").unwrap();
    let paths: Vec<_> = (0..300)
        .map(|i| match i % 4 {
            0 => format!("f{i}.js"),
            1 => format!("lib/f{i}.js"),
            2 => format!("lib/deep/f{i}.js"),
            _ => format!("lib-other/f{i}.js"),
        })
        .collect();
    for (i, path) in paths.iter().enumerate() {
        let content = format!("module.exports = {i};");
        let stored = store.import_bytes(content.as_bytes(), i % 7 == 0).unwrap();
        foo.insert(path.clone(), stored);
    }

    // Pin several workers so the files really link concurrently even on a
    // single-CPU runner, where the default pool would have one.
    let linker = Linker::new(&store, LinkStrategy::Hardlink).with_link_concurrency(Some(4));
    let stats = linker
        .link_all(&project_dir, &make_graph(), &indices)
        .unwrap();
    assert_eq!(stats.files_linked, 303);

    let pkg = project_dir.join("node_modules/.aube/foo@1.0.0/node_modules/foo");
    for (i, path) in paths.iter().enumerate() {
        let file = pkg.join(path);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            format!("module.exports = {i};")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o111 != 0, i % 7 == 0, "exec bit of f{i}.js");
        }
    }
}

#[test]
fn large_hardlinked_package_invalidates_index_when_a_store_file_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();
    let (store, mut indices) = setup_store_with_files(dir.path());
    let foo = indices.get_mut("foo@1.0.0").unwrap();
    let stored = store.import_bytes(b"shared content", false).unwrap();
    for i in 0..300 {
        foo.insert(format!("f{i}.js"), stored.clone());
    }
    store.save_index("foo", "1.0.0", None, foo).unwrap();
    std::fs::remove_file(&foo["package.json"].store_path).unwrap();

    let linker = Linker::new(&store, LinkStrategy::Hardlink).with_link_concurrency(Some(4));
    let err = linker
        .link_all(&project_dir, &make_graph(), &indices)
        .expect_err("a missing CAS file must fail even within a large directory group");
    assert!(
        matches!(err, Error::MissingStoreFile { ref rel_path, .. } if rel_path == "package.json")
    );
    assert!(!store.index_dir().join("foo@1.0.0.json").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn large_flat_package_preserves_copy_fallback_across_filesystems() {
    use std::os::unix::fs::MetadataExt;

    let dir = tempfile::tempdir().unwrap();
    // Linux CI provides tmpfs here. Other environments may not expose a
    // second writable filesystem, so only run when EXDEV is reproducible.
    let Ok(project) = tempfile::tempdir_in("/dev/shm") else {
        return;
    };
    if dir.path().metadata().unwrap().dev() == project.path().metadata().unwrap().dev() {
        return;
    }
    let (store, mut indices) = setup_store_with_files(dir.path());
    let foo = indices.get_mut("foo@1.0.0").unwrap();
    for i in 0..300 {
        let content = format!("module.exports = {i};");
        foo.insert(
            format!("f{i}.js"),
            store.import_bytes(content.as_bytes(), i % 7 == 0).unwrap(),
        );
    }
    let linker =
        Linker::new_with_gvs(&store, LinkStrategy::Hardlink, false).with_link_concurrency(Some(4));
    let sample = &foo["f0.js"];
    let realized = linker
        .link_file_fresh(sample, "probe", &project.path().join("probe"), None)
        .unwrap();
    assert!(matches!(realized, LinkStrategy::Copy));

    let stats = linker
        .link_all(project.path(), &make_graph(), &indices)
        .unwrap();
    assert_eq!(stats.files_linked, 303);
    let pkg = project
        .path()
        .join("node_modules/.aube/foo@1.0.0/node_modules/foo");
    for i in 0..300 {
        let file = pkg.join(format!("f{i}.js"));
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            format!("module.exports = {i};")
        );
        assert_eq!(file.metadata().unwrap().mode() & 0o111 != 0, i % 7 == 0);
    }
    std::fs::write(pkg.join("f0.js"), b"changed").unwrap();
    assert_eq!(
        std::fs::read(&indices["foo@1.0.0"]["f0.js"].store_path).unwrap(),
        b"module.exports = 0;"
    );
}

#[cfg(not(windows))]
#[test]
fn test_recorded_gvs_dep_link_targets_match_disk() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();
    let (store, indices) = setup_store_with_files(dir.path());
    let virtual_store = store.virtual_store_dir();
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true);
    let graph = make_graph();

    // Once materializing and once reusing the existing entries.
    for _ in 0..2 {
        linker.link_all(&project_dir, &graph, &indices).unwrap();
        let recorded = linker
            .take_gvs_dep_link_targets()
            .expect("recorded under GVS");
        assert_eq!(recorded.len(), graph.packages.len());
        let foo = &recorded["foo@1.0.0"];
        assert_eq!(foo.len(), 1);
        let (dep_name, target) = &foo[0];
        assert_eq!(dep_name, "bar");
        let link = virtual_store
            .join(linker.virtual_store_subdir("foo@1.0.0"))
            .join("node_modules")
            .join(dep_name);
        assert_eq!(&std::fs::read_link(link).unwrap(), target);
        assert!(recorded["bar@2.0.0"].is_empty());
        std::fs::remove_dir_all(project_dir.join("node_modules")).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn a_relative_root_links_a_member_behind_a_symlink_from_where_it_really_is() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("ws");
    std::fs::create_dir_all(project_dir.join("packages")).unwrap();
    std::fs::create_dir_all(dir.path().join("outside/app")).unwrap();
    std::os::unix::fs::symlink("../../outside/app", project_dir.join("packages/app")).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let mut graph = make_graph();
    graph.importers.insert(
        "packages/app".to_string(),
        vec![DirectDep {
            name: "foo".to_string(),
            dep_path: "foo@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: None,
        }],
    );
    let cwd = std::env::current_dir().unwrap();
    let relative_root = pathdiff::diff_paths(&project_dir, &cwd).unwrap();
    assert!(relative_root.is_relative());

    Linker::new(&store, LinkStrategy::Copy)
        .link_workspace(&relative_root, &graph, &indices, &BTreeMap::new())
        .unwrap();

    assert!(
        dir.path()
            .join("outside/app/node_modules/foo/index.js")
            .exists()
    );
}

#[cfg(windows)]
#[test]
fn a_verbatim_root_links_a_member_behind_a_junction_from_where_it_really_is() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("ws");
    std::fs::create_dir_all(project_dir.join("packages")).unwrap();
    std::fs::create_dir_all(dir.path().join("outside/app")).unwrap();
    junction::create(
        dir.path().join("outside/app"),
        project_dir.join("packages/app"),
    )
    .unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let mut graph = make_graph();
    graph.importers.insert(
        "packages/app".to_string(),
        vec![DirectDep {
            name: "foo".to_string(),
            dep_path: "foo@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: None,
        }],
    );
    // `std::fs::canonicalize` returns a `\?\` path, the same form as
    // the member's real location.
    let verbatim_root = std::fs::canonicalize(&project_dir).unwrap();

    Linker::new(&store, LinkStrategy::Copy)
        .link_workspace(&verbatim_root, &graph, &indices, &BTreeMap::new())
        .unwrap();

    assert!(
        dir.path()
            .join("outside/app/node_modules/foo/index.js")
            .exists()
    );
}

#[cfg(unix)]
#[test]
fn relative_workspace_dirs_link_a_member_behind_a_symlink_to_its_sibling() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("ws");
    std::fs::create_dir_all(project_dir.join("packages/sib")).unwrap();
    std::fs::write(project_dir.join("packages/sib/package.json"), b"{}").unwrap();
    std::fs::create_dir_all(dir.path().join("outside/app")).unwrap();
    std::os::unix::fs::symlink("../../outside/app", project_dir.join("packages/app")).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let mut graph = make_graph();
    graph.importers.insert(
        "packages/app".to_string(),
        vec![DirectDep {
            name: "sib".to_string(),
            dep_path: "sib@link:../sib".to_string(),
            dep_type: DepType::Production,
            specifier: None,
        }],
    );
    let cwd = std::env::current_dir().unwrap();
    let relative_root = pathdiff::diff_paths(&project_dir, &cwd).unwrap();
    let workspace_dirs = BTreeMap::from([("sib".to_string(), relative_root.join("packages/sib"))]);

    Linker::new(&store, LinkStrategy::Copy)
        .link_workspace(&relative_root, &graph, &indices, &workspace_dirs)
        .unwrap();

    assert!(
        dir.path()
            .join("outside/app/node_modules/sib/package.json")
            .exists()
    );
}

/// The discussion #1811 graph: `is-odd@3.0.1 -> is-number@6.0.0` sits
/// at depth 1, `is-even@1.0.0 -> is-odd@0.1.2 -> is-number@3.0.0` at
/// depth 2, and the root declares `is-even` and `is-odd@3.0.1`.
/// `full_path_edges` stores dependency values as full dep paths, the way
/// the Yarn Berry, npm and bun readers do, instead of pnpm's version tails.
fn two_version_hidden_hoist_fixture(
    store: &Store,
    full_path_edges: bool,
) -> (LockfileGraph, BTreeMap<String, aube_store::PackageIndex>) {
    let mut graph = LockfileGraph::default();
    let mut indices = BTreeMap::new();
    for (dep_path, deps) in [
        ("is-even@1.0.0", &[("is-odd", "0.1.2")][..]),
        ("is-odd@0.1.2", &[("is-number", "3.0.0")]),
        ("is-odd@3.0.1", &[("is-number", "6.0.0")]),
        ("is-number@3.0.0", &[]),
        ("is-number@6.0.0", &[]),
    ] {
        let (name, version) = dep_path.rsplit_once('@').unwrap();
        let stored = store
            .import_bytes(format!("module.exports = '{dep_path}';").as_bytes(), false)
            .unwrap();
        let mut index = PackageIndex::default();
        index.insert("index.js".to_string(), stored);
        indices.insert(dep_path.to_string(), index);
        graph.packages.insert(
            dep_path.to_string(),
            LockedPackage {
                name: name.to_string(),
                version: version.to_string(),
                dep_path: dep_path.to_string(),
                dependencies: deps
                    .iter()
                    .map(|(n, v)| {
                        let value = if full_path_edges {
                            format!("{n}@{v}")
                        } else {
                            v.to_string()
                        };
                        (n.to_string(), value)
                    })
                    .collect(),
                ..Default::default()
            },
        );
    }
    let root = ["is-even@1.0.0", "is-odd@3.0.1"]
        .into_iter()
        .map(|dep_path| DirectDep {
            name: dep_path.rsplit_once('@').unwrap().0.to_string(),
            dep_path: dep_path.to_string(),
            dep_type: DepType::Production,
            specifier: None,
        })
        .collect();
    graph.importers.insert(".".to_string(), root);
    (graph, indices)
}

#[test]
fn hidden_hoist_prefers_shallowest_version_and_skips_root_deps() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();
    let store = Store::at(dir.path().join("store/files"));
    let (graph, indices) = two_version_hidden_hoist_fixture(&store, false);
    let linker = Linker::new(&store, LinkStrategy::Copy);
    linker.link_all(&project_dir, &graph, &indices).unwrap();

    let hidden = project_dir.join("node_modules/.aube/node_modules");
    assert_eq!(
        std::fs::read_to_string(hidden.join("is-number/index.js")).unwrap(),
        "module.exports = 'is-number@6.0.0';",
        "the depth-1 version must win over the depth-2 one"
    );
    for name in ["is-odd", "is-even"] {
        assert!(
            std::fs::symlink_metadata(hidden.join(name)).is_err(),
            "root direct dep {name} must not be hidden-hoisted"
        );
    }
    assert_eq!(
        std::fs::read_to_string(project_dir.join("node_modules/is-odd/index.js")).unwrap(),
        "module.exports = 'is-odd@3.0.1';"
    );
}

#[test]
fn hidden_hoist_depths_follow_full_dep_path_edges() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();
    let store = Store::at(dir.path().join("store/files"));
    let (graph, indices) = two_version_hidden_hoist_fixture(&store, true);
    let linker = Linker::new(&store, LinkStrategy::Copy);
    linker.link_all(&project_dir, &graph, &indices).unwrap();

    let hidden = project_dir.join("node_modules/.aube/node_modules");
    assert_eq!(
        std::fs::read_to_string(hidden.join("is-number/index.js")).unwrap(),
        "module.exports = 'is-number@6.0.0';"
    );
}

#[test]
fn hidden_hoist_keeps_root_deps_for_virtual_store_outside_project() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();
    let store = Store::at(dir.path().join("store/files"));
    let (graph, indices) = two_version_hidden_hoist_fixture(&store, false);
    let external = dir.path().join("external-store");
    let linker = Linker::new(&store, LinkStrategy::Copy).with_aube_dir_override(external.clone());
    linker.link_all(&project_dir, &graph, &indices).unwrap();

    // Packages under the external store never walk up to the project's
    // root `node_modules/`, so the root's own versions take the names.
    let hidden = external.join("node_modules");
    assert_eq!(
        std::fs::read_to_string(hidden.join("is-odd/index.js")).unwrap(),
        "module.exports = 'is-odd@3.0.1';"
    );
    assert_eq!(
        std::fs::read_to_string(hidden.join("is-number/index.js")).unwrap(),
        "module.exports = 'is-number@6.0.0';"
    );
}

#[test]
fn hidden_hoist_keeps_root_deps_when_root_links_are_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();
    let store = Store::at(dir.path().join("store/files"));
    let (graph, indices) = two_version_hidden_hoist_fixture(&store, false);
    let linker = Linker::new(&store, LinkStrategy::Copy).with_virtual_store_only(true);
    linker.link_all(&project_dir, &graph, &indices).unwrap();

    // `virtualStoreOnly` creates no root links, so the hidden tree is
    // the only place an undeclared root-dep import can resolve.
    assert!(std::fs::symlink_metadata(project_dir.join("node_modules/is-odd")).is_err());
    let hidden = project_dir.join("node_modules/.aube/node_modules");
    assert_eq!(
        std::fs::read_to_string(hidden.join("is-odd/index.js")).unwrap(),
        "module.exports = 'is-odd@3.0.1';"
    );
}

#[test]
fn virtual_store_only_keeps_a_virtual_store_dir_inside_a_physical_importer() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(project_dir.join("vendor/host")).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let mut graph = make_graph();
    graph
        .importers
        .insert("vendor/host".to_string(), Vec::new());
    let virtual_store = project_dir.join("vendor/host/node_modules/store");
    Linker::new(&store, LinkStrategy::Copy)
        .with_virtual_store_only(true)
        .with_aube_dir_override(virtual_store.clone())
        .link_all(&project_dir, &graph, &indices)
        .unwrap();

    assert!(virtual_store.join("foo@1.0.0").exists());
}

#[test]
fn project_local_closure_selects_chain_and_diamond_ancestors_only() {
    let mut graph = project_local_chain(2_048);
    for (name, dependencies) in [
        ("diamond", vec!["left", "right"]),
        ("left", vec!["p000000"]),
        ("right", vec!["p000000"]),
        ("cycle-a", vec!["cycle-b"]),
        ("cycle-b", vec!["cycle-a", "diamond"]),
        ("unrelated-a", vec!["unrelated-b"]),
        ("unrelated-b", vec!["unrelated-a"]),
    ] {
        let key = format!("{name}@1.0.0");
        graph.packages.insert(
            key.clone(),
            LockedPackage {
                name: name.into(),
                version: "1.0.0".into(),
                dep_path: key,
                dependencies: dependencies
                    .into_iter()
                    .map(|name| (name.into(), "1.0.0".into()))
                    .collect(),
                ..Default::default()
            },
        );
    }
    // A selected package's other children must remain shareable.
    graph
        .packages
        .get_mut("diamond@1.0.0")
        .unwrap()
        .dependencies
        .insert("unrelated-a".into(), "1.0.0".into());
    let source = aube_lockfile::LocalSource::Directory("deps/local".into());
    let mut expected: std::collections::BTreeSet<_> =
        (0..2_048).map(|i| format!("p{i:06}@1.0.0")).collect();
    expected.insert(source.dep_path("zlocal"));
    expected.extend(
        ["cycle-a", "cycle-b", "diamond", "left", "right"].map(|name| format!("{name}@1.0.0")),
    );
    assert_eq!(project_local_dependency_closure(&graph), expected);
    expected.extend(["unrelated-a@1.0.0".into(), "unrelated-b@1.0.0".into()]);
    assert_eq!(
        project_local_dependency_closure_with_seeds(&graph, ["unrelated-a@1.0.0".into()]),
        expected,
    );
}

#[test]
fn project_local_closure_handles_a_hundred_thousand_parent_first_packages() {
    let graph = project_local_chain(100_000);
    let expected: std::collections::BTreeSet<_> = graph.packages.keys().cloned().collect();
    assert_eq!(project_local_dependency_closure(&graph), expected);
}

fn project_local_chain(length: usize) -> LockfileGraph {
    let source = aube_lockfile::LocalSource::Directory("deps/local".into());
    let key = source.dep_path("zlocal");
    let mut graph = LockfileGraph::default();
    graph.packages.insert(
        key.clone(),
        LockedPackage {
            name: "zlocal".into(),
            version: "1.0.0".into(),
            dep_path: key,
            local_source: Some(source),
            ..Default::default()
        },
    );
    for i in 0..length {
        let name = format!("p{i:06}");
        let key = format!("{name}@1.0.0");
        let child = if i + 1 == length {
            ("zlocal".into(), "file:deps/./local".into())
        } else {
            (format!("p{:06}", i + 1), "1.0.0".into())
        };
        graph.packages.insert(
            key.clone(),
            LockedPackage {
                name,
                version: "1.0.0".into(),
                dep_path: key,
                dependencies: BTreeMap::from([child]),
                ..Default::default()
            },
        );
    }
    graph
}

#[test]
fn local_peer_dependents_stay_in_each_project() {
    use aube_lockfile::LocalSource;

    for gvs in [false, true] {
        for workspace in [false, true] {
            for source in [
                LocalSource::Directory("app/deps/react".into()),
                LocalSource::Tarball("app/deps/react.tgz".into()),
                LocalSource::Link("app/deps/react".into()),
            ] {
                let dir = tempfile::tempdir().unwrap();
                let (store, mut indices) = setup_store_with_files(dir.path());
                let peer_key = source.dep_path("react");
                let peer_edge = match &source {
                    LocalSource::Directory(_) => "file:app/deps/./react".to_string(),
                    LocalSource::Tarball(_) => "file:app/deps/react.tgz(bar@2.0.0)".to_string(),
                    _ => peer_key[6..].to_string(),
                };
                let consumer_key = format!("consumer@1.0.0(react@{peer_edge})");
                let graph = LockfileGraph {
                    importers: BTreeMap::from([
                        (
                            ".".into(),
                            if workspace {
                                vec![]
                            } else {
                                vec![DirectDep {
                                    name: "foo".into(),
                                    dep_path: "foo@1.0.0".into(),
                                    dep_type: DepType::Production,
                                    specifier: None,
                                }]
                            },
                        ),
                        (
                            "app".into(),
                            vec![DirectDep {
                                name: "consumer".into(),
                                dep_path: consumer_key.clone(),
                                dep_type: DepType::Production,
                                specifier: None,
                            }],
                        ),
                    ]),
                    packages: BTreeMap::from([
                        (
                            "foo@1.0.0".into(),
                            LockedPackage {
                                name: "foo".into(),
                                version: "1.0.0".into(),
                                dep_path: "foo@1.0.0".into(),
                                dependencies: BTreeMap::from([(
                                    "consumer".into(),
                                    consumer_key[9..].into(),
                                )]),
                                ..Default::default()
                            },
                        ),
                        (
                            consumer_key.clone(),
                            LockedPackage {
                                name: "consumer".into(),
                                version: "1.0.0".into(),
                                dep_path: consumer_key.clone(),
                                dependencies: BTreeMap::from([("react".into(), peer_edge.clone())]),
                                peer_dependencies: BTreeMap::from([("react".into(), "*".into())]),
                                ..Default::default()
                            },
                        ),
                        (
                            peer_key.clone(),
                            LockedPackage {
                                name: "react".into(),
                                version: "1.0.0".into(),
                                dep_path: peer_key.clone(),
                                local_source: Some(source.clone()),
                                dependencies: BTreeMap::from([("bar".into(), "2.0.0".into())]),
                                ..Default::default()
                            },
                        ),
                        (
                            "bar@2.0.0".into(),
                            LockedPackage {
                                name: "bar".into(),
                                version: "2.0.0".into(),
                                dep_path: "bar@2.0.0".into(),
                                ..Default::default()
                            },
                        ),
                    ]),
                    ..Default::default()
                };
                indices.insert(consumer_key.clone(), indices["foo@1.0.0"].clone());
                let hashes =
                    aube_lockfile::graph_hash::compute_graph_hashes(&graph, &|_| false, None);
                let mut installed_peers = Vec::new();
                for generation in ["first", "second"] {
                    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, gvs)
                        .with_hoist(false)
                        .with_graph_hashes(hashes.clone());
                    let linker = if generation == "second" {
                        linker.with_precomputed_project_local_dep_paths(std::sync::Arc::new(
                            project_local_dependency_closure(&graph),
                        ))
                    } else {
                        linker
                    };
                    let project = dir.path().join(generation);
                    let peer_source = project.join("app/deps/react");
                    std::fs::create_dir_all(&peer_source).unwrap();
                    std::fs::write(peer_source.join("index.js"), generation).unwrap();
                    let mut peer_index = PackageIndex::default();
                    peer_index.insert(
                        "index.js".into(),
                        store.import_bytes(generation.as_bytes(), false).unwrap(),
                    );
                    indices.insert(peer_key.clone(), peer_index);
                    for _ in 0..2 {
                        if workspace {
                            linker
                                .link_workspace(&project, &graph, &indices, &BTreeMap::new())
                                .unwrap();
                        } else {
                            linker.link_all(&project, &graph, &indices).unwrap();
                        }
                    }
                    let aube_dir = project.join("node_modules/.aube");
                    let consumer_entry = aube_dir.join(linker.aube_dir_entry_name(&consumer_key));
                    let peer_link = consumer_entry.join("node_modules/react");
                    assert_eq!(
                        std::fs::read_to_string(peer_link.join("index.js")).unwrap(),
                        generation
                    );
                    assert!(
                        !std::fs::symlink_metadata(&consumer_entry)
                            .unwrap()
                            .file_type()
                            .is_symlink()
                    );
                    assert!(
                        !std::fs::symlink_metadata(aube_dir.join("foo@1.0.0"))
                            .unwrap()
                            .file_type()
                            .is_symlink()
                    );
                    if !matches!(source, LocalSource::Link(_)) {
                        assert!(
                            aube_dir
                                .join(linker.aube_dir_entry_name(&peer_key))
                                .join("node_modules/bar/index.js")
                                .exists()
                        );
                    }
                    if gvs {
                        assert!(
                            std::fs::symlink_metadata(aube_dir.join("bar@2.0.0"))
                                .unwrap()
                                .file_type()
                                .is_symlink()
                        );
                        assert!(
                            !store
                                .virtual_store_dir()
                                .join(linker.virtual_store_subdir(&consumer_key))
                                .exists()
                        );
                    }
                    installed_peers.push(peer_link);
                }
                assert_eq!(
                    std::fs::read_to_string(installed_peers[0].join("index.js")).unwrap(),
                    "first"
                );
            }
        }
    }
}

#[test]
fn a_tree_linked_as_it_stands_changes_no_entry_before_the_gate() {
    for gvs in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path().join("project");
        std::fs::create_dir_all(&project_dir).unwrap();
        let (store, indices) = setup_store_with_files(dir.path());
        let graph = make_graph();
        let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, gvs);
        assert!(!linker.changes_installed_entries_before_gate(&project_dir, &graph, None));
        linker.link_all(&project_dir, &graph, &indices).unwrap();

        let relink = Linker::new_with_gvs(&store, LinkStrategy::Copy, gvs);
        assert!(
            !relink.changes_installed_entries_before_gate(&project_dir, &graph, None),
            "gvs={gvs}"
        );
        assert!(
            relink
                .with_force(true)
                .changes_installed_entries_before_gate(&project_dir, &graph, None),
            "gvs={gvs}: --force rebuilds every entry"
        );
    }
}

#[test]
fn a_moved_shared_store_path_is_a_change_before_the_gate() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();
    let (store, indices) = setup_store_with_files(dir.path());
    let graph = make_graph();
    Linker::new_with_gvs(&store, LinkStrategy::Copy, true)
        .link_all(&project_dir, &graph, &indices)
        .unwrap();

    // A new engine or build policy moves a build-allowed package's
    // shared-store path, so its installed entry would be repointed.
    let mut node_hash = BTreeMap::new();
    node_hash.insert("foo@1.0.0".to_string(), "newengine".to_string());
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true)
        .with_graph_hashes(GraphHashes { node_hash });
    assert!(linker.changes_installed_entries_before_gate(&project_dir, &graph, None));
}

#[test]
fn an_installed_local_directory_is_a_change_before_the_gate() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();
    let (store, _) = setup_store_with_files(dir.path());
    let source = aube_lockfile::LocalSource::Directory("deps/local".into());
    let dep_path = source.dep_path("local");
    let mut graph = LockfileGraph::default();
    graph.packages.insert(
        dep_path.clone(),
        LockedPackage {
            name: "local".into(),
            version: "1.0.0".into(),
            dep_path: dep_path.clone(),
            local_source: Some(source),
            ..Default::default()
        },
    );
    for gvs in [false, true] {
        let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, gvs);
        let entry = project_dir
            .join("node_modules/.aube")
            .join(linker.aube_dir_entry_name(&dep_path));
        let _ = std::fs::remove_dir_all(&entry);
        // A new `file:` directory is placed where nothing links to it yet.
        assert!(!linker.changes_installed_entries_before_gate(&project_dir, &graph, None));
        // An installed one is rebuilt in place on every link.
        std::fs::create_dir_all(&entry).unwrap();
        assert!(
            linker.changes_installed_entries_before_gate(&project_dir, &graph, None),
            "gvs={gvs}"
        );
    }
}

#[test]
fn a_moved_nested_link_in_an_installed_tarball_is_a_change_before_the_gate() {
    use aube_lockfile::LocalSource;
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    for sub in ["deps/old", "deps/new", "packages/ws-old", "packages/ws-new"] {
        std::fs::create_dir_all(project_dir.join(sub)).unwrap();
    }
    let (store, _) = setup_store_with_files(dir.path());
    let link = LocalSource::Link("deps/new".into());
    let link_dep_path = link.dep_path("linked");
    let tarball = LocalSource::Tarball("deps/pkg.tgz".into());
    let tarball_dep_path = tarball.dep_path("pkg");
    let mut graph = LockfileGraph::default();
    graph.packages.insert(
        link_dep_path.clone(),
        LockedPackage {
            name: "linked".into(),
            version: "0.0.0".into(),
            dep_path: link_dep_path.clone(),
            local_source: Some(link),
            ..Default::default()
        },
    );
    let mut dependencies = BTreeMap::new();
    dependencies.insert(
        "linked".to_string(),
        link_dep_path.strip_prefix("linked@").unwrap().to_string(),
    );
    dependencies.insert("ws".to_string(), "1.0.0".to_string());
    graph.packages.insert(
        tarball_dep_path.clone(),
        LockedPackage {
            name: "pkg".into(),
            version: "1.0.0".into(),
            dep_path: tarball_dep_path.clone(),
            dependencies,
            local_source: Some(tarball),
            ..Default::default()
        },
    );
    let mut workspace_dirs = BTreeMap::new();
    workspace_dirs.insert("ws".to_string(), project_dir.join("packages/ws-new"));

    let linker = Linker::new(&store, LinkStrategy::Copy);
    let nm = project_dir
        .join("node_modules/.aube")
        .join(linker.aube_dir_entry_name(&tarball_dep_path))
        .join("node_modules");
    std::fs::create_dir_all(&nm).unwrap();
    let relink = |name: &str, target: &str| {
        let link = nm.join(name);
        let _ = std::fs::remove_dir(&link).or_else(|_| std::fs::remove_file(&link));
        sys::create_dir_link(&project_dir.join(target), &link).unwrap();
    };
    // Installed before the `link:` target and the workspace package
    // moved: the entry stays, but its links would be repointed.
    relink("linked", "deps/old");
    relink("ws", "packages/ws-old");
    assert!(linker.changes_installed_entries_before_gate(&project_dir, &graph, None));
    relink("linked", "deps/new");
    assert!(!linker.changes_installed_entries_before_gate(&project_dir, &graph, None));
    assert!(linker.changes_installed_entries_before_gate(
        &project_dir,
        &graph,
        Some(&workspace_dirs)
    ));
    relink("ws", "packages/ws-new");
    assert!(!linker.changes_installed_entries_before_gate(
        &project_dir,
        &graph,
        Some(&workspace_dirs)
    ));
}
