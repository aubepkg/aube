//! Package trees are macOS-only in production, but everything around the
//! directory clone is platform-neutral: other platforms copy in tests.

use super::*;
use aube_lockfile::{DepType, DirectDep, LockedPackage, LockfileGraph};
use aube_store::Store;

const FOO: &str = "foo@1.0.0";
const FOO_JS: &[u8] = b"module.exports = 'foo';\n";

struct Fixture {
    dir: tempfile::TempDir,
    store: Store,
    graph: LockfileGraph,
    indices: BTreeMap<String, PackageIndex>,
}

impl Fixture {
    /// `foo`, which has a nested file and an executable, depends on
    /// `@scope/bar`.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("store/files"));
        let mut graph = LockfileGraph::default();
        let mut indices = BTreeMap::new();
        let foo_files: &[(&str, &[u8], bool)] = &[
            ("package.json", b"{\"name\":\"foo\"}", false),
            ("lib/index.js", FOO_JS, false),
            ("bin/foo", b"#!/bin/sh\n", true),
        ];
        let bar_files: &[(&str, &[u8], bool)] = &[("index.js", b"bar", false)];
        for (name, version, deps, files) in [
            ("foo", "1.0.0", vec![("@scope/bar", "2.0.0")], foo_files),
            ("@scope/bar", "2.0.0", vec![], bar_files),
        ] {
            let mut index = PackageIndex::default();
            for &(path, bytes, executable) in files {
                index.insert(
                    path.to_string(),
                    store.import_bytes(bytes, executable).unwrap(),
                );
            }
            let dep_path = format!("{name}@{version}");
            let integrity = integrity(name);
            store
                .save_index(name, version, Some(&integrity), &index)
                .unwrap();
            indices.insert(dep_path.clone(), index);
            graph.packages.insert(
                dep_path.clone(),
                LockedPackage {
                    name: name.to_string(),
                    version: version.to_string(),
                    integrity: Some(integrity),
                    dependencies: deps
                        .into_iter()
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .collect(),
                    dep_path,
                    ..Default::default()
                },
            );
        }
        graph.importers.insert(
            ".".to_string(),
            vec![DirectDep {
                name: "foo".to_string(),
                dep_path: FOO.to_string(),
                dep_type: DepType::Production,
                specifier: None,
            }],
        );
        Self {
            dir,
            store,
            graph,
            indices,
        }
    }

    fn linker(&self) -> Linker {
        let mut linker = Linker::new_with_gvs(&self.store, LinkStrategy::Copy, false);
        linker.package_trees = true;
        linker
    }

    fn project(&self, name: &str) -> PathBuf {
        let project = self.dir.path().join(name);
        std::fs::create_dir_all(&project).unwrap();
        project
    }

    fn tree(&self) -> PathBuf {
        self.store
            .package_tree_path("foo", "1.0.0", &integrity("foo"))
    }

    fn empty_content_store(&self) {
        std::fs::remove_dir_all(self.store.root()).unwrap();
        std::fs::create_dir_all(self.store.root()).unwrap();
    }
}

fn integrity(name: &str) -> String {
    // Any well-formed SHA-512 string; only its identity matters here.
    let fill = if name == "foo" { "A" } else { "B" };
    format!("sha512-{}A==", fill.repeat(85))
}

fn installed_foo(project: &Path) -> PathBuf {
    project.join("node_modules/foo")
}

#[test]
fn second_install_clones_the_tree_without_index_or_content_store() {
    let fx = Fixture::new();
    fx.linker()
        .link_all(&fx.project("first"), &fx.graph, &fx.indices)
        .unwrap();
    assert!(fx.tree().is_dir());
    assert!(
        !fx.tree().join("node_modules").exists(),
        "dependency links belong to the project, not the tree"
    );

    fx.empty_content_store();
    let second = fx.project("second");
    let stats = fx
        .linker()
        .link_all(&second, &fx.graph, &BTreeMap::new())
        .unwrap();

    assert_eq!(stats.packages_linked, 2);
    let foo = installed_foo(&second);
    assert_eq!(std::fs::read(foo.join("lib/index.js")).unwrap(), FOO_JS);
    let real = std::fs::canonicalize(&foo).unwrap();
    assert_eq!(
        std::fs::read(real.parent().unwrap().join("@scope/bar/index.js")).unwrap(),
        b"bar"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(foo.join("bin/foo"))
            .unwrap()
            .permissions();
        assert_ne!(mode.mode() & 0o111, 0, "executable bit must survive");
    }
}

#[test]
fn workspace_install_uses_trees() {
    let fx = Fixture::new();
    fx.linker()
        .link_workspace(
            &fx.project("first"),
            &fx.graph,
            &fx.indices,
            &BTreeMap::new(),
        )
        .unwrap();
    fx.empty_content_store();
    let second = fx.project("second");
    fx.linker()
        .link_workspace(&second, &fx.graph, &BTreeMap::new(), &BTreeMap::new())
        .unwrap();
    assert!(installed_foo(&second).join("lib/index.js").is_file());
}

#[test]
fn editing_an_installed_file_leaves_the_tree_alone() {
    let fx = Fixture::new();
    let project = fx.project("first");
    fx.linker()
        .link_all(&project, &fx.graph, &fx.indices)
        .unwrap();
    std::fs::write(installed_foo(&project).join("lib/index.js"), "edited").unwrap();
    assert_eq!(
        std::fs::read(fx.tree().join("lib/index.js")).unwrap(),
        FOO_JS
    );
}

#[test]
fn patched_packages_never_reach_the_tree() {
    let fx = Fixture::new();
    let patch = "diff --git a/lib/index.js b/lib/index.js\n--- a/lib/index.js\n+++ b/lib/index.js\n@@ -1 +1 @@\n-module.exports = 'foo';\n+module.exports = 'patched';\n";
    let patches = Patches::from([(FOO.to_string(), patch.to_string())]);
    let patched = |project: &Path, indices| {
        fx.linker()
            .with_patches(patches.clone())
            .link_all(project, &fx.graph, indices)
            .unwrap();
        std::fs::read_to_string(installed_foo(project).join("lib/index.js")).unwrap()
    };

    assert!(patched(&fx.project("first"), &fx.indices).contains("patched"));
    assert!(!fx.tree().exists(), "a patched copy must not be saved");

    fx.linker()
        .link_all(&fx.project("plain"), &fx.graph, &fx.indices)
        .unwrap();
    assert!(patched(&fx.project("second"), &BTreeMap::new()).contains("patched"));
    assert_eq!(
        std::fs::read(fx.tree().join("lib/index.js")).unwrap(),
        FOO_JS
    );
}

#[test]
fn force_ignores_and_replaces_a_damaged_tree() {
    let fx = Fixture::new();
    fx.linker()
        .link_all(&fx.project("first"), &fx.graph, &fx.indices)
        .unwrap();
    std::fs::write(fx.tree().join("lib/index.js"), "damaged").unwrap();

    let second = fx.project("second");
    let linker = fx.linker().with_force(true);
    assert!(
        linker
            .existing_package_tree(&fx.graph.packages[FOO])
            .is_none()
    );
    linker.link_all(&second, &fx.graph, &fx.indices).unwrap();

    for root in [installed_foo(&second), fx.tree()] {
        assert_eq!(std::fs::read(root.join("lib/index.js")).unwrap(), FOO_JS);
    }
}

#[test]
fn packages_placed_during_fetch_do_not_save_trees() {
    let fx = Fixture::new();
    let linker = fx.linker();
    let aube_dir = linker.aube_dir_for(&fx.project("first"));
    linker
        .ensure_in_aube_dir(
            &aube_dir,
            FOO,
            &fx.graph.packages[FOO],
            &fx.indices[FOO],
            &mut LinkStats::default(),
            None,
        )
        .unwrap();
    assert!(!fx.store.package_trees_dir().exists());
}

#[test]
fn trees_are_off_with_the_global_virtual_store_or_without_integrity() {
    let fx = Fixture::new();
    fx.linker()
        .link_all(&fx.project("first"), &fx.graph, &fx.indices)
        .unwrap();
    let mut pkg = fx.graph.packages[FOO].clone();
    assert!(fx.linker().existing_package_tree(&pkg).is_some());
    let global = fx.linker().with_use_global_virtual_store(true);
    assert!(global.existing_package_tree(&pkg).is_none());
    pkg.integrity = None;
    assert!(fx.linker().existing_package_tree(&pkg).is_none());
}

/// A dangling symlink makes the copy that stands in for `clonefile` fail.
/// `clonefile` itself copies such a link, so macOS can't use this trick.
#[cfg(target_os = "linux")]
fn make_uncloneable(tree: &Path) {
    std::os::unix::fs::symlink("missing", tree.join("dangling")).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn unusable_tree_falls_back_to_the_content_store() {
    let fx = Fixture::new();
    fx.linker()
        .link_all(&fx.project("first"), &fx.graph, &fx.indices)
        .unwrap();
    make_uncloneable(&fx.tree());

    let second = fx.project("second");
    fx.linker()
        .link_all(&second, &fx.graph, &BTreeMap::new())
        .unwrap();
    let foo = installed_foo(&second);
    assert_eq!(std::fs::read(foo.join("lib/index.js")).unwrap(), FOO_JS);
    assert!(foo.join("dangling").symlink_metadata().is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn unusable_tree_is_dropped_when_the_store_lost_the_package_too() {
    let fx = Fixture::new();
    fx.linker()
        .link_all(&fx.project("first"), &fx.graph, &fx.indices)
        .unwrap();
    make_uncloneable(&fx.tree());
    fx.empty_content_store();

    let err = fx
        .linker()
        .link_all(&fx.project("second"), &fx.graph, &BTreeMap::new())
        .unwrap_err();
    assert!(matches!(err, Error::MissingPackageIndex(_)), "{err}");
    assert!(
        !fx.tree().exists(),
        "a leftover tree would stop the next install from downloading the package"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn trees_are_off_when_the_project_is_on_another_volume() {
    let fx = Fixture::new();
    let same = fx.dir.path().join("not/created/yet");
    assert!(
        fx.linker()
            .with_package_tree_destination(&same)
            .package_trees
    );
    // `/proc` is always a filesystem of its own.
    let other = Path::new("/proc/self");
    assert!(
        !fx.linker()
            .with_package_tree_destination(other)
            .package_trees
    );
}

/// What a concurrent `--force` leaves for an install whose fetch phase had
/// already seen the tree.
#[test]
fn vanished_tree_has_the_whole_store_copy_checked() {
    let fx = Fixture::new();
    // The quick check only looks at the first file, so lose a later one.
    let loaded = fx
        .store
        .load_index("foo", "1.0.0", Some(&integrity("foo")))
        .unwrap();
    let lost = loaded.values().last().unwrap();
    std::fs::remove_file(&lost.store_path).unwrap();
    let err = fx
        .linker()
        .link_all(&fx.project("first"), &fx.graph, &BTreeMap::new())
        .unwrap_err();
    assert!(matches!(err, Error::MissingPackageIndex(_)), "{err}");
}

#[test]
fn force_drops_a_damaged_tree_it_cannot_replace() {
    let fx = Fixture::new();
    fx.linker()
        .link_all(&fx.project("first"), &fx.graph, &fx.indices)
        .unwrap();
    std::fs::write(fx.tree().join("lib/index.js"), "damaged").unwrap();

    // A patched package never saves a tree, so nothing replaces this one.
    let patch = "diff --git a/lib/index.js b/lib/index.js\n--- a/lib/index.js\n+++ b/lib/index.js\n@@ -1 +1 @@\n-module.exports = 'foo';\n+module.exports = 'patched';\n";
    fx.linker()
        .with_force(true)
        .with_patches(Patches::from([(FOO.to_string(), patch.to_string())]))
        .link_all(&fx.project("second"), &fx.graph, &fx.indices)
        .unwrap();
    assert!(!fx.tree().exists());
}

#[cfg(unix)]
#[test]
fn force_reports_a_tree_it_cannot_move() {
    use std::os::unix::fs::PermissionsExt;
    let fx = Fixture::new();
    fx.linker()
        .link_all(&fx.project("first"), &fx.graph, &fx.indices)
        .unwrap();
    let shard = fx.tree().parent().unwrap().to_path_buf();
    let mode = |mode| {
        std::fs::set_permissions(&shard, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    mode(0o555);
    // Root can write there regardless, and then there is nothing to test.
    if std::fs::create_dir(shard.join("probe")).is_err() {
        let linker = fx.linker().with_force(true);
        let second = fx.project("second");
        linker.link_all(&second, &fx.graph, &fx.indices).unwrap();
        assert!(installed_foo(&second).join("lib/index.js").is_file());
        assert!(
            linker
                .warned_tree_not_replaced
                .load(std::sync::atomic::Ordering::Relaxed)
        );
    }
    mode(0o755);
}

#[test]
fn tree_with_a_directory_for_a_manifest_is_replaced() {
    let fx = Fixture::new();
    fx.linker()
        .link_all(&fx.project("first"), &fx.graph, &fx.indices)
        .unwrap();
    let manifest = fx.tree().join("package.json");
    std::fs::remove_file(&manifest).unwrap();
    std::fs::create_dir(&manifest).unwrap();

    let second = fx.project("second");
    fx.linker()
        .link_all(&second, &fx.graph, &BTreeMap::new())
        .unwrap();
    assert!(installed_foo(&second).join("package.json").is_file());
    assert!(manifest.is_file());
}

#[cfg(unix)]
#[test]
fn unreadable_tree_is_skipped_and_replaced() {
    use std::os::unix::fs::PermissionsExt;
    for unreadable in ["", "package.json"] {
        let fx = Fixture::new();
        fx.linker()
            .link_all(&fx.project("first"), &fx.graph, &fx.indices)
            .unwrap();
        let path = fx.tree().join(unreadable);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root can open it regardless, and then there is nothing to test.
        if std::fs::File::open(fx.tree().join("package.json")).is_ok() {
            return;
        }

        let pkg = &fx.graph.packages[FOO];
        assert!(fx.linker().existing_package_tree(pkg).is_none());
        let second = fx.project("second");
        fx.linker()
            .link_all(&second, &fx.graph, &BTreeMap::new())
            .unwrap();
        assert!(std::fs::read(installed_foo(&second).join("package.json")).is_ok());
        assert!(fx.linker().existing_package_tree(pkg).is_some());

        // Let the temporary directory be deleted.
        for entry in std::fs::read_dir(fx.tree().parent().unwrap()).unwrap() {
            let entry = entry.unwrap().path();
            let _ = std::fs::set_permissions(entry, std::fs::Permissions::from_mode(0o755));
        }
    }
}
