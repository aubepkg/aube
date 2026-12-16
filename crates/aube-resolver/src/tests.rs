use super::*;
use aube_registry::{Dist, Packument, VersionMetadata};
use miette::Diagnostic;

#[test]
fn no_match_help_renders_context() {
    let err = Error::NoMatch(Box::new(NoMatchDetails {
        name: "bisection".into(),
        range: "^9.9.9".into(),
        importer: "packages/app".into(),
        ancestors: vec![("parent-pkg".into(), "1.2.3".into())],
        original_spec: Some("catalog:evens".into()),
        available: vec!["1.0.1".into(), "1.0.0".into(), "0.1.0".into()],
        total_versions: 3,
        only_prereleases: false,
    }));
    let help = err.help().expect("help set").to_string();
    assert!(help.contains("importer: packages/app"));
    assert!(help.contains("chain: parent-pkg@1.2.3 > bisection"));
    assert!(help.contains("original spec: `catalog:evens`"));
    assert!(help.contains("available versions: 1.0.1, 1.0.0, 0.1.0"));
}

#[test]
fn no_match_help_flags_empty_packument() {
    let err = Error::NoMatch(Box::new(NoMatchDetails {
        name: "ghost".into(),
        range: "^1".into(),
        importer: ".".into(),
        ancestors: vec![],
        original_spec: None,
        available: vec![],
        total_versions: 0,
        only_prereleases: false,
    }));
    let help = err.help().expect("help set").to_string();
    assert!(help.contains("packument has no versions"));
    assert!(!help.contains("importer:"));
}

#[test]
fn no_match_help_flags_prerelease_only_packument() {
    let err = Error::NoMatch(Box::new(NoMatchDetails {
        name: "bleeding".into(),
        range: "^1".into(),
        importer: ".".into(),
        ancestors: vec![],
        original_spec: None,
        available: vec!["2.0.0-rc.3".into(), "2.0.0-rc.2".into()],
        total_versions: 2,
        only_prereleases: true,
    }));
    let help = err.help().expect("help set").to_string();
    assert!(help.contains("no stable versions published"));
    assert!(help.contains("2.0.0-rc.3"));
    assert!(help.contains("bleeding@2.0.0-rc.3"));
    assert!(help.contains("`next` dist-tag"));
}

#[test]
fn build_age_gate_resolves_dist_tag_range() {
    let packument = make_packument("foo", &["1.0.0", "2.0.0", "3.0.0"], "3.0.0");
    let task = ResolveTask {
        name: "foo".into(),
        range: "latest".into(),
        dep_type: DepType::Production,
        is_root: true,
        parent: None,
        importer: ".".into(),
        original_specifier: None,
        lockfile_override_specifier: None,
        real_name: None,
        ancestors: Arc::from([]),
        range_from_override: false,
    };
    let d = build_age_gate(&task, &packument, 60);
    // `latest` → 3.0.0; the exact-version range only matches 3.0.0.
    assert_eq!(d.gated, vec!["3.0.0".to_string()]);
}

#[test]
fn build_no_match_falls_back_to_prereleases() {
    let packument = make_packument(
        "alpha",
        &["1.0.0-alpha.1", "1.0.0-alpha.2"],
        "1.0.0-alpha.2",
    );
    let task = ResolveTask {
        name: "alpha".into(),
        range: "^2".into(),
        dep_type: DepType::Production,
        is_root: true,
        parent: None,
        importer: ".".into(),
        original_specifier: None,
        lockfile_override_specifier: None,
        real_name: None,
        ancestors: Arc::from([]),
        range_from_override: false,
    };
    let d = build_no_match(&task, &packument);
    assert!(d.only_prereleases);
    assert_eq!(d.total_versions, 2);
    assert_eq!(
        d.available,
        vec!["1.0.0-alpha.2".to_string(), "1.0.0-alpha.1".to_string()]
    );
}

#[test]
fn classify_registry_error_is_case_insensitive() {
    assert!(matches!(
        classify_registry_error("fetch https://reg.example: HTTP 403"),
        RegistryErrorKind::Fetch
    ));
    assert!(matches!(
        classify_registry_error("fetch https://reg.example: http 403"),
        RegistryErrorKind::Fetch
    ));
    assert!(matches!(
        classify_registry_error("tarball https://x/y.tgz: Integrity mismatch"),
        RegistryErrorKind::Tarball
    ));
    assert!(matches!(
        classify_registry_error("readPackage hook: TypeError"),
        RegistryErrorKind::Hook
    ));
    assert!(matches!(
        classify_registry_error("READPACKAGE hook: error"),
        RegistryErrorKind::Hook
    ));
}

#[test]
fn classify_registry_error_prefers_hook_over_http_url() {
    // `readPackage hook:` messages can embed an HTTPS URL from the
    // hook's own error payload — must land in Hook, not Fetch.
    assert!(matches!(
        classify_registry_error(
            "readPackage hook: Error: failed to fetch https://internal.example/thing"
        ),
        RegistryErrorKind::Hook
    ));
    assert!(matches!(
        classify_registry_error("readPackage hook: TypeError: Cannot read property"),
        RegistryErrorKind::Hook
    ));
}

#[test]
fn unknown_catalog_entry_help_explains_chained_value() {
    // Chained-catalog case: the help path suggests a concrete semver
    // range instead of listing siblings (which would match the user's
    // own input and produce a bogus "did you mean `react`?").
    let err = Error::UnknownCatalogEntry(Box::new(CatalogDetails {
        name: "react".into(),
        spec: "catalog:".into(),
        catalog: "default (value catalog:other is itself a catalog: reference, catalogs \
                 cannot chain)"
            .into(),
        available: Vec::new(),
        chained_value: Some("catalog:other".into()),
    }));
    let help = err.help().expect("help set").to_string();
    assert!(!help.contains("did you mean"));
    assert!(!help.contains("is empty"));
    assert!(help.contains("catalogs cannot chain"));
    assert!(help.contains("catalog:other"));
    assert!(help.contains("concrete semver range"));
}

#[test]
fn classify_registry_error_prefers_git_over_http_url() {
    // `git resolve {range}: ...` with an https:// or git+https:// range
    // must land in Git, not Fetch — the substring `http` inside the URL
    // would otherwise steal it into the Fetch bucket.
    assert!(matches!(
        classify_registry_error("git resolve https://github.com/foo/bar.git#v1: auth failed"),
        RegistryErrorKind::Git
    ));
    assert!(matches!(
        classify_registry_error("git resolve git+https://host/x.git: ref not found"),
        RegistryErrorKind::Git
    ));
    assert!(matches!(
        classify_registry_error("git task panicked: join error"),
        RegistryErrorKind::Git
    ));
    assert!(matches!(
        classify_registry_error("git dep https://github.com/...: nested install failed"),
        RegistryErrorKind::Git
    ));
}

#[test]
fn age_gate_help_lists_gated_versions_and_bypass() {
    let err = Error::AgeGate(Box::new(AgeGateDetails {
        name: "lodash".into(),
        range: "^4".into(),
        minutes: 60,
        importer: "packages/app".into(),
        ancestors: vec![("parent".into(), "1.0.0".into())],
        gated: vec!["4.17.21".into(), "4.17.20".into()],
    }));
    let help = err.help().expect("help set").to_string();
    assert!(help.contains("importer: packages/app"));
    assert!(help.contains("chain: parent@1.0.0 > lodash"));
    assert!(help.contains("blocked by age gate: 4.17.21, 4.17.20"));
    assert!(help.contains("minimumReleaseAgeStrict=false"));
    assert!(help.contains("minimumReleaseAgeExclude"));
}

#[test]
fn registry_help_classifies_common_subtypes() {
    let tarball = format_registry_help("lodash", "tarball https://x/y.tgz: eof");
    assert!(tarball.contains("aube store prune"));
    let fetch = format_registry_help("lodash", "fetch https://registry.npmjs.org: 403");
    assert!(fetch.contains("registry URL"));
    let git = format_registry_help("some-pkg", "git resolve git+ssh://...: auth");
    assert!(git.contains("git dep"));
    let local = format_registry_help("pkg", "unparseable local specifier: file:../x");
    assert!(local.contains("local specifier"));
    let hook = format_registry_help("pkg", "readPackage hook: TypeError");
    assert!(hook.contains("readPackage"));
    let bug = format_registry_help("(resolver)", "3 transitives still deferred");
    assert!(bug.contains("report at"));
}

#[test]
fn unknown_catalog_help_lists_defined() {
    let err = Error::UnknownCatalog(Box::new(CatalogDetails {
        name: "react".into(),
        spec: "catalog:missing".into(),
        catalog: "missing".into(),
        available: vec!["default".into(), "evens".into()],
        chained_value: None,
    }));
    let help = err.help().expect("help set").to_string();
    assert!(help.contains("defined catalogs: default, evens"));
}

#[test]
fn unknown_catalog_help_when_none_defined() {
    let err = Error::UnknownCatalog(Box::new(CatalogDetails {
        name: "react".into(),
        spec: "catalog:".into(),
        catalog: "default".into(),
        available: vec![],
        chained_value: None,
    }));
    let help = err.help().expect("help set").to_string();
    assert!(help.contains("no catalogs are defined"));
}

#[test]
fn unknown_catalog_entry_help_suggests_similar() {
    let err = Error::UnknownCatalogEntry(Box::new(CatalogDetails {
        name: "reactt".into(),
        spec: "catalog:".into(),
        catalog: "default".into(),
        available: vec!["react".into(), "react-dom".into()],
        chained_value: None,
    }));
    let help = err.help().expect("help set").to_string();
    assert!(help.contains("defines: react, react-dom"));
    assert!(help.contains("did you mean `react`"));
}

#[test]
fn exotic_subdep_help_shows_chain_and_fix() {
    let err = Error::BlockedExoticSubdep(Box::new(ExoticSubdepDetails {
        name: "xlsx".into(),
        spec: "https://cdn.sheetjs.com/xlsx-0.20.3.tgz".into(),
        parent: "some-pkg@1.0.0".into(),
        ancestors: vec![("some-pkg".into(), "1.0.0".into())],
        importer: ".".into(),
    }));
    let help = err.help().expect("help set").to_string();
    assert!(help.contains("chain: some-pkg@1.0.0 > xlsx"));
    assert!(help.contains("pin `xlsx`"));
    assert!(help.contains("blockExoticSubdepsExclude=xlsx"));
    assert!(help.contains("blockExoticSubdeps=false"));
}

#[test]
fn test_version_satisfies() {
    assert!(version_satisfies("4.17.21", "^4.17.0"));
    assert!(version_satisfies("4.17.21", "^4.0.0"));
    assert!(!version_satisfies("3.10.0", "^4.0.0"));
    assert!(version_satisfies("1.0.0", ">=1.0.0"));
    assert!(version_satisfies("2.0.0", ">=1.0.0 <3.0.0"));
}

#[test]
fn test_version_satisfies_exact() {
    assert!(version_satisfies("1.0.0", "1.0.0"));
    assert!(!version_satisfies("1.0.1", "1.0.0"));
}

#[test]
fn test_version_satisfies_tilde() {
    assert!(version_satisfies("1.2.3", "~1.2.0"));
    assert!(version_satisfies("1.2.9", "~1.2.0"));
    assert!(!version_satisfies("1.3.0", "~1.2.0"));
}

#[test]
fn test_version_satisfies_star() {
    assert!(version_satisfies("1.0.0", "*"));
    assert!(version_satisfies("99.99.99", "*"));
}

#[test]
fn test_version_satisfies_invalid() {
    assert!(!version_satisfies("notaversion", "^1.0.0"));
    assert!(!version_satisfies("1.0.0", "notarange"));
}

#[test]
fn test_version_satisfies_empty_range_is_any() {
    // `hashring@0.0.8` in the wild declares `"bisection": ""`.
    // npm / pnpm / yarn treat empty and whitespace-only ranges as
    // `"*"`; aube must match.
    assert!(version_satisfies("0.0.3", ""));
    assert!(version_satisfies("99.99.99", ""));
    assert!(version_satisfies("1.2.3", "   "));
}

#[test]
fn dependency_policy_default_blocks_exotic_subdeps() {
    assert!(DependencyPolicy::default().block_exotic_subdeps);
}

#[test]
fn dependency_policy_default_allowlist_is_empty() {
    let policy = DependencyPolicy::default();
    assert!(policy.block_exotic_subdeps_exclude.is_empty());
    assert!(policy.blocks_exotic_subdep("xlsx"));
}

#[test]
fn exotic_allowlist_exempts_only_the_named_package() {
    let (allowlist, errors) = crate::ExoticSubdepAllowlist::parse_lossy(["xlsx"]);
    assert!(errors.is_empty());
    let policy = DependencyPolicy {
        block_exotic_subdeps_exclude: allowlist,
        ..Default::default()
    };
    assert!(!policy.blocks_exotic_subdep("xlsx"));
    // The rest of the graph stays gated — that is the whole point of the
    // list over flipping `blockExoticSubdeps` off.
    assert!(policy.blocks_exotic_subdep("left-pad"));
}

#[test]
fn exotic_allowlist_supports_scope_globs() {
    let (allowlist, errors) = crate::ExoticSubdepAllowlist::parse_lossy(["@myorg/*"]);
    assert!(errors.is_empty());
    assert!(allowlist.allows("@myorg/internal-tool"));
    assert!(!allowlist.allows("@otherorg/tool"));
    assert!(!allowlist.allows("myorg"));
}

#[test]
fn exotic_allowlist_rejects_version_selectors_and_keeps_the_rest() {
    // An exotic dep is identified by a URL, so a semver range can never
    // match. Accepting the entry would silently drop the exemption; the
    // valid sibling must still survive so one typo doesn't fail an install
    // the user already approved.
    let (allowlist, errors) =
        crate::ExoticSubdepAllowlist::parse_lossy(["xlsx@^0.20", "@myorg/pkg"]);
    assert_eq!(errors.len(), 1);
    assert!(errors[0].to_string().contains("xlsx@^0.20"));
    assert!(!allowlist.allows("xlsx"));
    assert!(allowlist.allows("@myorg/pkg"));
}

#[test]
fn exotic_allowlist_rejects_names_that_could_never_match() {
    // `@scope` has no version separator, so it used to compile straight to
    // an exact matcher for the literal "@scope". No package is named that —
    // a scoped package is always `@scope/name` — so the entry was a silent
    // no-op rather than the exemption the user wrote.
    let (allowlist, errors) = crate::ExoticSubdepAllowlist::parse_lossy(["@scope"]);
    assert_eq!(errors.len(), 1);
    assert!(errors[0].to_string().contains("@scope"));
    assert!(allowlist.is_empty());

    // Whitespace is never part of a package name either.
    let (allowlist, errors) = crate::ExoticSubdepAllowlist::parse_lossy(["x lsx"]);
    assert_eq!(errors.len(), 1);
    assert!(allowlist.is_empty());

    // Misplaced slashes compile to equally unmatchable literals: an
    // unscoped name cannot contain one, and a scoped name takes exactly one.
    for bad in ["foo/bar", "@scope/pkg/extra", "@/pkg", "@scope/"] {
        let (allowlist, errors) = crate::ExoticSubdepAllowlist::parse_lossy([bad]);
        assert_eq!(errors.len(), 1, "{bad} should be rejected");
        assert!(allowlist.is_empty(), "{bad} should compile to no matcher");
    }

    // Shape is all that is policed. Uppercase is invalid for new npm
    // packages but real ones predate the rule, and rejecting them would
    // break a working allowlist.
    let (allowlist, errors) = crate::ExoticSubdepAllowlist::parse_lossy(["JSONStream"]);
    assert!(errors.is_empty());
    assert!(allowlist.allows("JSONStream"));

    // Both scoped halves present is the valid form, glob in either half.
    for good in ["@scope/pkg", "@myorg/*", "@*/pkg", "xlsx", "*"] {
        let (allowlist, errors) = crate::ExoticSubdepAllowlist::parse_lossy([good]);
        assert!(errors.is_empty(), "{good} should parse");
        assert_eq!(allowlist.len(), 1, "{good} should compile to a matcher");
    }

    // A bad entry must not take a good sibling down with it.
    let (allowlist, errors) = crate::ExoticSubdepAllowlist::parse_lossy(["@scope", "xlsx"]);
    assert_eq!(errors.len(), 1);
    assert!(allowlist.allows("xlsx"));
}

#[test]
fn exotic_allowlist_is_inert_when_the_gate_is_off() {
    let (allowlist, _) = crate::ExoticSubdepAllowlist::parse_lossy(["xlsx"]);
    let policy = DependencyPolicy {
        block_exotic_subdeps: false,
        block_exotic_subdeps_exclude: allowlist,
        ..Default::default()
    };
    assert!(!policy.blocks_exotic_subdep("xlsx"));
    assert!(!policy.blocks_exotic_subdep("left-pad"));
}

#[test]
fn exotic_allowlist_skips_empty_entries() {
    // An empty `.npmrc` value or a stray trailing comma must not compile
    // into a matcher — `NameMatcher::compile("")` would otherwise decide
    // what an empty pattern means.
    let (allowlist, errors) = crate::ExoticSubdepAllowlist::parse_lossy(["", "xlsx"]);
    assert!(errors.is_empty());
    assert_eq!(allowlist.len(), 1);
    assert!(!allowlist.allows(""));
}

#[test]
fn exotic_subdeps_from_local_parents_are_allowed() {
    let task = ResolveTask {
        name: "xlsx".to_string(),
        range: "https://cdn.sheetjs.com/xlsx-0.20.3/xlsx-0.20.3.tgz".to_string(),
        dep_type: DepType::Production,
        is_root: false,
        parent: Some("pi-web-ui@file+abc123".to_string()),
        importer: ".".to_string(),
        original_specifier: None,
        lockfile_override_specifier: None,
        real_name: None,
        ancestors: Arc::from([]),
        range_from_override: false,
    };
    let mut resolved = BTreeMap::new();
    resolved.insert(
        "pi-web-ui@file+abc123".to_string(),
        LockedPackage {
            name: "pi-web-ui".to_string(),
            version: "0.68.1".to_string(),
            dep_path: "pi-web-ui@file+abc123".to_string(),
            local_source: Some(LocalSource::Directory(PathBuf::from("packages/web-ui"))),
            ..Default::default()
        },
    );

    assert!(!should_block_exotic_subdep(&task, &resolved, true));
}

#[test]
fn exotic_subdeps_from_unknown_parents_stay_blocked() {
    let task = ResolveTask {
        name: "xlsx".to_string(),
        range: "https://cdn.sheetjs.com/xlsx-0.20.3/xlsx-0.20.3.tgz".to_string(),
        dep_type: DepType::Production,
        is_root: false,
        parent: Some("pi-web-ui@file+missing".to_string()),
        importer: ".".to_string(),
        original_specifier: None,
        lockfile_override_specifier: None,
        real_name: None,
        ancestors: Arc::from([]),
        range_from_override: false,
    };

    assert!(should_block_exotic_subdep(&task, &BTreeMap::new(), true));
}

#[test]
fn exotic_subdeps_from_registry_parents_stay_blocked() {
    let task = ResolveTask {
        name: "xlsx".to_string(),
        range: "https://cdn.sheetjs.com/xlsx-0.20.3/xlsx-0.20.3.tgz".to_string(),
        dep_type: DepType::Production,
        is_root: false,
        parent: Some("pi-web-ui@0.68.1".to_string()),
        importer: ".".to_string(),
        original_specifier: None,
        lockfile_override_specifier: None,
        real_name: None,
        ancestors: Arc::from([]),
        range_from_override: false,
    };
    let mut resolved = BTreeMap::new();
    resolved.insert(
        "pi-web-ui@0.68.1".to_string(),
        LockedPackage {
            name: "pi-web-ui".to_string(),
            version: "0.68.1".to_string(),
            dep_path: "pi-web-ui@0.68.1".to_string(),
            ..Default::default()
        },
    );

    assert!(should_block_exotic_subdep(&task, &resolved, true));
}

#[test]
fn strip_alias_prefix_extracts_version_tail() {
    assert_eq!(strip_alias_prefix("npm:bar@1.2.3"), "1.2.3");
    assert_eq!(
        strip_alias_prefix("npm:@descript/immer@6.0.9-patched.1"),
        "6.0.9-patched.1"
    );
    assert_eq!(strip_alias_prefix("jsr:@std/fmt@1.0.0"), "1.0.0");
    assert_eq!(strip_alias_prefix("^1.2.3"), "^1.2.3");
    // Edge cases: alias without a version tail falls through.
    assert_eq!(strip_alias_prefix("npm:bar"), "bar");
    assert_eq!(strip_alias_prefix("jsr:^1.0.0"), "^1.0.0");
}

#[test]
fn pick_override_spec_respects_aliased_version_tail() {
    use override_rule::compile;
    // Override `immer@>=7.0.0 <9.0.6`, real dep is
    // `npm:@descript/immer@6.0.9-patched.1`. The version tail is
    // outside the selector's range, so the override must NOT fire
    // (pnpm parity). Regression for #174.
    let mut raw = BTreeMap::new();
    raw.insert("immer@>=7.0.0 <9.0.6".to_string(), "11.1.4".to_string());
    let rules = compile(&raw);
    assert_eq!(
        pick_override_spec(&rules, "immer", "npm:@descript/immer@6.0.9-patched.1", &[]),
        None,
    );
    // A matching version tail still fires.
    assert_eq!(
        pick_override_spec(&rules, "immer", "npm:@descript/immer@8.0.0", &[]),
        Some("11.1.4".to_string()),
    );
}

#[test]
fn package_extension_selector_matches_scoped_and_versioned_names() {
    assert!(package_selector_matches(
        "@scope/pkg@^1",
        "@scope/pkg",
        "1.2.3"
    ));
    assert!(package_selector_matches("plain", "plain", "9.0.0"));
    assert!(!package_selector_matches(
        "@scope/pkg@^2",
        "@scope/pkg",
        "1.2.3"
    ));
}

#[test]
fn package_extension_selector_matches_wildcard_on_unparseable_version() {
    // A `name@*` selector must match even when the version isn't valid
    // semver — git/tarball packages can carry odd version strings, and
    // `*` means "any version" regardless. Regression guard for
    // packageExtensions targeting git deps (e.g. injecting a runtime
    // connector into a github: package) being silently skipped.
    assert!(package_selector_matches("host@*", "host", "not-a-semver"));
    assert!(package_selector_matches("host@*", "host", "2.59.3"));
    assert!(package_selector_matches("host", "host", "whatever-ref"));
    assert!(!package_selector_matches("host@*", "other", "1.0.0"));
}

#[test]
fn package_extensions_inject_into_flat_dep_map() {
    // The non-registry (git/tarball/dir) resolve path carries a flat
    // `name -> range` dep map. A matching `@*` extension must inject its
    // `dependencies` so they get resolved + linked as siblings.
    let mut deps = BTreeMap::new();
    deps.insert("existing".to_string(), "1.0.0".to_string());
    let extension = PackageExtension {
        selector: "juggler@*".to_string(),
        dependencies: [
            (
                "connector".to_string(),
                "github:org/connector#abc".to_string(),
            ),
            ("existing".to_string(), "9.9.9".to_string()),
        ]
        .into_iter()
        .collect(),
        optional_dependencies: BTreeMap::new(),
        peer_dependencies: BTreeMap::new(),
        peer_dependencies_meta: BTreeMap::new(),
    };

    apply_package_extensions_to_deps("juggler", "0.0.0-git", &mut deps, &[extension]);

    // Injected dep is added...
    assert_eq!(deps.get("connector").unwrap(), "github:org/connector#abc");
    // ...but the package's own declared dep stays authoritative.
    assert_eq!(deps.get("existing").unwrap(), "1.0.0");
}

#[test]
fn package_extensions_skip_flat_dep_map_on_selector_mismatch() {
    let mut deps = BTreeMap::new();
    let extension = PackageExtension {
        selector: "other@*".to_string(),
        dependencies: [("connector".to_string(), "1.0.0".to_string())]
            .into_iter()
            .collect(),
        optional_dependencies: BTreeMap::new(),
        peer_dependencies: BTreeMap::new(),
        peer_dependencies_meta: BTreeMap::new(),
    };
    apply_package_extensions_to_deps("juggler", "1.0.0", &mut deps, &[extension]);
    assert!(deps.is_empty());
}

#[test]
fn package_extensions_merge_dependency_maps() {
    let mut pkg = make_version("host", "1.0.0");
    let extension = PackageExtension {
        selector: "host@1".to_string(),
        dependencies: [("missing".to_string(), "^2.0.0".to_string())]
            .into_iter()
            .collect(),
        optional_dependencies: BTreeMap::new(),
        peer_dependencies: [("peer".to_string(), "^3.0.0".to_string())]
            .into_iter()
            .collect(),
        peer_dependencies_meta: [(
            "peer".to_string(),
            aube_registry::PeerDepMeta { optional: true },
        )]
        .into_iter()
        .collect(),
    };

    apply_package_extensions(&mut pkg, &[extension]);

    assert_eq!(pkg.dependencies.get("missing").unwrap(), "^2.0.0");
    assert_eq!(pkg.peer_dependencies.get("peer").unwrap(), "^3.0.0");
    assert!(pkg.peer_dependencies_meta.get("peer").unwrap().optional);
}

#[test]
fn package_extensions_do_not_overwrite_existing_dependency_maps() {
    let mut pkg = make_version("host", "1.0.0");
    pkg.dependencies
        .insert("dep".to_string(), "^1.0.0".to_string());
    pkg.optional_dependencies
        .insert("optional".to_string(), "^2.0.0".to_string());
    pkg.peer_dependencies
        .insert("peer".to_string(), "^3.0.0".to_string());
    pkg.peer_dependencies_meta.insert(
        "peer".to_string(),
        aube_registry::PeerDepMeta { optional: false },
    );

    let extension = PackageExtension {
        selector: "host".to_string(),
        dependencies: [
            ("dep".to_string(), "^9.0.0".to_string()),
            ("missing".to_string(), "^4.0.0".to_string()),
        ]
        .into_iter()
        .collect(),
        optional_dependencies: [
            ("optional".to_string(), "^9.0.0".to_string()),
            ("missing-optional".to_string(), "^5.0.0".to_string()),
        ]
        .into_iter()
        .collect(),
        peer_dependencies: [
            ("peer".to_string(), "^9.0.0".to_string()),
            ("missing-peer".to_string(), "^6.0.0".to_string()),
        ]
        .into_iter()
        .collect(),
        peer_dependencies_meta: [
            (
                "peer".to_string(),
                aube_registry::PeerDepMeta { optional: true },
            ),
            (
                "missing-peer".to_string(),
                aube_registry::PeerDepMeta { optional: true },
            ),
        ]
        .into_iter()
        .collect(),
    };

    apply_package_extensions(&mut pkg, &[extension]);

    assert_eq!(pkg.dependencies.get("dep").unwrap(), "^1.0.0");
    assert_eq!(pkg.dependencies.get("missing").unwrap(), "^4.0.0");
    assert_eq!(pkg.optional_dependencies.get("optional").unwrap(), "^2.0.0");
    assert_eq!(
        pkg.optional_dependencies.get("missing-optional").unwrap(),
        "^5.0.0"
    );
    assert_eq!(pkg.peer_dependencies.get("peer").unwrap(), "^3.0.0");
    assert_eq!(pkg.peer_dependencies.get("missing-peer").unwrap(), "^6.0.0");
    assert!(!pkg.peer_dependencies_meta.get("peer").unwrap().optional);
    assert!(
        pkg.peer_dependencies_meta
            .get("missing-peer")
            .unwrap()
            .optional
    );
}

#[test]
fn allowed_deprecated_versions_match_package_ranges() {
    let allowed = [("old".to_string(), "<2".to_string())]
        .into_iter()
        .collect();

    assert!(is_deprecation_allowed("old", "1.9.0", &allowed));
    assert!(!is_deprecation_allowed("old", "2.0.0", &allowed));
    assert!(!is_deprecation_allowed("other", "1.0.0", &allowed));
}

#[test]
fn test_dep_path_for() {
    assert_eq!(dep_path_for("lodash", "4.17.21"), "lodash@4.17.21");
    assert_eq!(dep_path_for("@babel/core", "7.24.0"), "@babel/core@7.24.0");
}

fn make_version(name: &str, version: &str) -> VersionMetadata {
    VersionMetadata {
        name: name.to_string(),
        version: version.to_string(),
        dependencies: BTreeMap::new(),
        dev_dependencies: BTreeMap::new(),
        peer_dependencies: BTreeMap::new(),
        peer_dependencies_meta: BTreeMap::new(),
        optional_dependencies: BTreeMap::new(),
        bundled_dependencies: None,
        dist: Some(Dist {
            tarball: format!("https://registry.npmjs.org/{name}/-/{name}-{version}.tgz"),
            integrity: Some(format!("sha512-fake-{name}-{version}")),
            shasum: None,
            unpacked_size: None,
            attestations: None,
        }),
        os: vec![],
        cpu: vec![],
        libc: vec![],
        engines: BTreeMap::new(),
        license: None,
        funding_url: None,
        bin: BTreeMap::new(),
        has_install_script: false,
        deprecated: None,
        npm_user: None,
    }
}

fn make_packument(name: &str, versions: &[&str], latest: &str) -> Packument {
    let mut ver_map = BTreeMap::new();
    for v in versions {
        ver_map.insert(v.to_string(), make_version(name, v));
    }
    let mut dist_tags = BTreeMap::new();
    dist_tags.insert("latest".to_string(), latest.to_string());
    Packument {
        name: name.to_string(),
        modified: None,
        versions: ver_map,
        dist_tags,
        time: BTreeMap::new(),
    }
}

#[test]
fn test_pick_version_highest_match() {
    // `latest=2.0.0` does NOT satisfy `^1.0.0` (`<2.0.0`), so the
    // dist-tag preference doesn't apply and we fall through to the
    // strictly-highest version inside the range — 1.2.0.
    let packument = make_packument("foo", &["1.0.0", "1.1.0", "1.2.0", "2.0.0"], "2.0.0");
    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        false,
        None,
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.version, "1.2.0");
}

#[test]
fn test_pick_version_prefers_dist_tag_latest_when_in_range() {
    // npm/pnpm parity: when `dist-tags.latest` falls inside the
    // user's range, return the publisher's tagged build instead of
    // the highest version — the publisher used `latest` to anchor
    // the canonical install; a stray higher version inside the
    // range (hotfix on an old line, withdrawn experimental publish,
    // mid-rollback intermediary) shouldn't silently win.
    //
    // Regression for the pnpm_update.bats `add_dist_tag latest 100.0.0
    // -> aube add foo@^100.0.0` flow, which expects the lockfile to
    // pin 100.0.0 even though 100.1.0 is available.
    let packument = make_packument("foo", &["1.0.0", "1.1.0", "1.2.0"], "1.0.0");
    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        false,
        None,
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.version, "1.0.0");
}

#[test]
fn test_pick_version_falls_through_when_latest_outside_range() {
    // `latest=2.0.0` is outside the user's `^1.0.0`, so the dist-tag
    // preference is a no-op; the strictly-highest matching version
    // (1.1.0) wins.
    let packument = make_packument("foo", &["1.0.0", "1.1.0", "2.0.0"], "2.0.0");
    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        false,
        None,
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.version, "1.1.0");
}

/// Mark `version` deprecated in an already-built test packument.
fn deprecate(packument: &mut Packument, version: &str, reason: &str) {
    packument
        .versions
        .get_mut(version)
        .expect("version present in test packument")
        .deprecated = Some(reason.to_string());
}

#[test]
fn test_pick_version_skips_deprecated_when_range_admits_another() {
    // Real case: `codemirror@6.65.7` is an accidentally mis-tagged
    // republish of `5.65.7`, so it sorts above every genuine 6.x.
    // A plain highest-satisfying scan hands it to anyone whose range
    // reaches past `dist-tags.latest`; pnpm re-picks among the
    // non-deprecated versions instead.
    let mut packument = make_packument("foo", &["1.0.0", "1.1.0", "1.99.0", "2.0.0"], "2.0.0");
    deprecate(&mut packument, "1.99.0", "mis-tagged instance of 0.99.0");
    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        false,
        None,
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.version, "1.1.0");
}

#[test]
fn test_pick_version_keeps_deprecated_when_nothing_else_matches() {
    // The deprecation preference is a tiebreak, not a filter: a range
    // that only reaches deprecated versions still resolves.
    let mut packument = make_packument("foo", &["1.0.0", "1.1.0", "2.0.0"], "2.0.0");
    deprecate(&mut packument, "1.0.0", "unsupported");
    deprecate(&mut packument, "1.1.0", "unsupported");
    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        false,
        None,
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.version, "1.1.0");
}

#[test]
fn test_pick_version_lowest_skips_deprecated_floor() {
    // TimeBased mode picks the floor of the range, but a deprecated
    // floor is no safer than a live one — take the lowest version the
    // publisher hasn't withdrawn.
    let mut packument = make_packument("foo", &["1.0.0", "1.1.0", "1.2.0"], "1.2.0");
    deprecate(&mut packument, "1.0.0", "critical bug, upgrade");
    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        true,
        None,
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.version, "1.1.0");
}

#[test]
fn test_pick_version_lowest_ignores_dist_tag_preference() {
    // TimeBased mode (`pick_lowest=true`) wants the floor of the
    // range, not whatever the publisher tagged latest. Confirm the
    // dist-tag preference is suppressed when pick_lowest is set.
    let packument = make_packument("foo", &["1.0.0", "1.1.0", "1.2.0"], "1.2.0");
    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        true,
        None,
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.version, "1.0.0");
}

#[test]
fn test_pick_version_exact() {
    let packument = make_packument("foo", &["1.0.0", "1.1.0"], "1.1.0");
    let result = pick_version(
        &packument,
        "1.0.0",
        None,
        false,
        None,
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.version, "1.0.0");
}

#[test]
fn test_pick_version_no_match() {
    let packument = make_packument("foo", &["1.0.0", "1.1.0"], "1.1.0");
    let result = pick_version(
        &packument,
        "^2.0.0",
        None,
        false,
        None,
        None,
        false,
        |_, _| false,
    );
    assert!(matches!(result, PickResult::NoMatch));
}

#[test]
fn test_pick_version_strict_distinguishes_age_gate_from_no_match() {
    // A version satisfies the range but is filtered by the cutoff.
    // Strict mode should report `AgeGated`, not `NoMatch`, so the
    // caller can surface a meaningful error message.
    let mut packument = make_packument("foo", &["1.0.0", "1.1.0"], "1.1.0");
    packument
        .time
        .insert("1.0.0".into(), "2024-01-01T00:00:00.000Z".into());
    packument
        .time
        .insert("1.1.0".into(), "2024-06-01T00:00:00.000Z".into());
    let cutoff = "2020-01-01T00:00:00.000Z";
    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        false,
        Some(cutoff),
        None,
        true,
        |_, _| false,
    );
    assert!(matches!(result, PickResult::AgeGated));

    // No version satisfies the range at all → still NoMatch even
    // in strict mode.
    let result = pick_version(
        &packument,
        "^9.0.0",
        None,
        false,
        Some(cutoff),
        None,
        true,
        |_, _| false,
    );
    assert!(matches!(result, PickResult::NoMatch));
}

#[test]
fn test_pick_version_prefers_locked() {
    let packument = make_packument("foo", &["1.0.0", "1.1.0", "1.2.0"], "1.2.0");
    let result = pick_version(
        &packument,
        "^1.0.0",
        Some("1.1.0"),
        false,
        None,
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.version, "1.1.0");
}

#[test]
fn test_pick_version_locked_out_of_range() {
    let packument = make_packument("foo", &["1.0.0", "2.0.0"], "2.0.0");
    // Locked version doesn't satisfy range, should pick highest match
    let result = pick_version(
        &packument,
        "^2.0.0",
        Some("1.0.0"),
        false,
        None,
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.version, "2.0.0");
}

#[test]
fn test_pick_version_dist_tag() {
    let packument = make_packument("foo", &["1.0.0", "2.0.0-beta.1"], "1.0.0");
    let result = pick_version(
        &packument,
        "latest",
        None,
        false,
        None,
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.version, "1.0.0");
}

#[test]
fn test_pick_version_lowest_picks_smallest_satisfying() {
    let packument = make_packument("foo", &["1.0.0", "1.1.0", "1.2.0", "2.0.0"], "2.0.0");
    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        true,
        None,
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.version, "1.0.0");
}

#[test]
fn test_pick_version_cutoff_filters_future_versions() {
    let mut packument = make_packument("foo", &["1.0.0", "1.1.0", "1.2.0"], "1.2.0");
    packument
        .time
        .insert("1.0.0".into(), "2020-01-01T00:00:00.000Z".into());
    packument
        .time
        .insert("1.1.0".into(), "2021-01-01T00:00:00.000Z".into());
    packument
        .time
        .insert("1.2.0".into(), "2023-01-01T00:00:00.000Z".into());
    // Highest pick, but cutoff forbids 1.2.0 → fall back to 1.1.0.
    let cutoff = "2022-06-01T00:00:00.000Z";
    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        false,
        Some(cutoff),
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.version, "1.1.0");
}

#[test]
fn test_pick_version_lenient_falls_back_to_lowest_when_cutoff_excludes_all() {
    // Mirrors pnpm's lenient `pickPackageFromMetaUsingTime`: when
    // every satisfying version is younger than the cutoff, fall
    // back to the lowest satisfying version (ignoring the cutoff).
    let mut packument = make_packument("foo", &["1.0.0", "1.1.0", "1.2.0"], "1.2.0");
    packument
        .time
        .insert("1.0.0".into(), "2024-01-01T00:00:00.000Z".into());
    packument
        .time
        .insert("1.1.0".into(), "2024-06-01T00:00:00.000Z".into());
    packument
        .time
        .insert("1.2.0".into(), "2025-01-01T00:00:00.000Z".into());
    let cutoff = "2020-01-01T00:00:00.000Z";
    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        false,
        Some(cutoff),
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.version, "1.0.0");
}

#[test]
fn test_pick_version_strict_returns_age_gated_when_cutoff_excludes_all() {
    let mut packument = make_packument("foo", &["1.0.0", "1.1.0"], "1.1.0");
    packument
        .time
        .insert("1.0.0".into(), "2024-01-01T00:00:00.000Z".into());
    packument
        .time
        .insert("1.1.0".into(), "2024-06-01T00:00:00.000Z".into());
    let cutoff = "2020-01-01T00:00:00.000Z";
    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        false,
        Some(cutoff),
        None,
        true,
        |_, _| false,
    );
    assert!(matches!(result, PickResult::AgeGated));
}

#[test]
fn test_pick_version_age_exempt_waves_version_past_cutoff() {
    let mut packument = make_packument("foo", &["1.0.0", "1.1.0"], "1.1.0");
    packument
        .time
        .insert("1.0.0".into(), "2024-01-01T00:00:00.000Z".into());
    packument
        .time
        .insert("1.1.0".into(), "2024-06-01T00:00:00.000Z".into());
    let cutoff = "2020-01-01T00:00:00.000Z";
    // Exempting every version (as a name-only / glob rule does) lets the
    // otherwise age-gated highest version through instead of failing.
    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        false,
        Some(cutoff),
        None,
        true,
        |_, _| true,
    );
    assert_eq!(result.unwrap().version, "1.1.0");
}

#[test]
fn test_pick_version_age_exempt_still_blocked_by_time_cutoff() {
    // `minimumReleaseAgeExclude` relaxes only the minimumReleaseAge
    // age-gate, never the time-based resolution wall. Even with every
    // version exempt, the time-based `exempt_cutoff` still forbids
    // versions published after it — 1.1.0 (2024-06) is past the wall,
    // so the pick falls back to 1.0.0 (2024-01).
    let mut packument = make_packument("foo", &["1.0.0", "1.1.0"], "1.1.0");
    packument
        .time
        .insert("1.0.0".into(), "2024-01-01T00:00:00.000Z".into());
    packument
        .time
        .insert("1.1.0".into(), "2024-06-01T00:00:00.000Z".into());
    // `cutoff` is the merged min(minimumReleaseAge, time-based); the
    // exclude relaxes the minimumReleaseAge leg, but the time-based wall
    // (`exempt_cutoff`) stays in force for exempt versions.
    let cutoff = "2020-01-01T00:00:00.000Z";
    let exempt_cutoff = "2024-03-01T00:00:00.000Z";
    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        false,
        Some(cutoff),
        Some(exempt_cutoff),
        false,
        |_, _| true,
    );
    assert_eq!(result.unwrap().version, "1.0.0");
}

#[test]
fn test_pick_version_age_exempt_time_cutoff_age_gates_in_strict_mode() {
    // When the time-based wall excludes every satisfying version, even a
    // fully-exempt package hard-fails in strict mode — the exclude
    // cannot punch through the time-based wall.
    let mut packument = make_packument("foo", &["1.0.0", "1.1.0"], "1.1.0");
    packument
        .time
        .insert("1.0.0".into(), "2024-01-01T00:00:00.000Z".into());
    packument
        .time
        .insert("1.1.0".into(), "2024-06-01T00:00:00.000Z".into());
    let cutoff = "2020-01-01T00:00:00.000Z";
    let exempt_cutoff = "2023-01-01T00:00:00.000Z";
    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        false,
        Some(cutoff),
        Some(exempt_cutoff),
        true,
        |_, _| true,
    );
    assert!(matches!(result, PickResult::AgeGated));
}

#[test]
fn test_pick_version_lenient_fallback_respects_time_cutoff() {
    // The lenient (non-strict) fallback bypasses the minimumReleaseAge
    // gate but must NOT bypass the time-based wall. With every
    // satisfying version past `exempt_cutoff`, even non-strict mode
    // age-gates instead of silently returning a walled-off version
    // through the fallback path.
    let mut packument = make_packument("foo", &["1.0.0", "1.1.0"], "1.1.0");
    packument
        .time
        .insert("1.0.0".into(), "2024-01-01T00:00:00.000Z".into());
    packument
        .time
        .insert("1.1.0".into(), "2024-06-01T00:00:00.000Z".into());
    let cutoff = "2020-01-01T00:00:00.000Z";
    let exempt_cutoff = "2023-01-01T00:00:00.000Z";
    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        false,
        Some(cutoff),
        Some(exempt_cutoff),
        false,
        |_, _| true,
    );
    assert!(matches!(result, PickResult::AgeGated));
}

#[test]
fn test_minimum_release_age_cutoff_format() {
    let mra = MinimumReleaseAge {
        minutes: 60,
        ..Default::default()
    };
    let cutoff = mra.cutoff().expect("non-zero minutes produces a cutoff");
    // Sanity-check the shape; the actual instant depends on now().
    assert_eq!(cutoff.len(), 24, "ISO-8601 with millis is 24 chars");
    assert!(cutoff.ends_with("Z"));
    assert_eq!(&cutoff[4..5], "-");
    assert_eq!(&cutoff[10..11], "T");
}

#[test]
fn test_minimum_release_age_zero_disables() {
    let mra = MinimumReleaseAge::default();
    assert!(mra.cutoff().is_none());
}

#[tokio::test]
async fn minimum_release_age_fetches_full_packument_directly() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut packument = make_packument("foo", &["1.0.0"], "1.0.0");
    packument.modified = Some("2024-01-01T00:00:00.000Z".to_string());
    let body = serde_json::to_vec(&packument).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let requests = Arc::new(AtomicUsize::new(0));
    let request_count = requests.clone();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            request_count.fetch_add(1, Ordering::Relaxed);
            let body = body.clone();
            tokio::spawn(async move {
                let mut buf = [0_u8; 2048];
                let _ = socket.read(&mut buf).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                socket.write_all(&body).await.unwrap();
            });
        }
    });

    let base = std::env::temp_dir().join(format!(
        "aube-resolver-mra-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let cache_dir = base.join("packuments");
    let full_cache_dir = base.join("packuments-full");
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::create_dir_all(&full_cache_dir).unwrap();

    let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
    let mut resolver = Resolver::new(client)
        .with_packument_cache(cache_dir)
        .with_packument_full_cache(full_cache_dir)
        .with_minimum_release_age(Some(MinimumReleaseAge {
            minutes: 60,
            ..Default::default()
        }));
    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("foo".to_string(), "1.0.0".to_string());

    let graph = resolver.resolve(&manifest, None).await.unwrap();

    assert!(graph_has_package(&graph, "foo", "1.0.0"));
    assert_eq!(requests.load(Ordering::Relaxed), 1);
    server.abort();
    let _ = std::fs::remove_dir_all(base);
}

/// npmjs.org omits `time` from abbreviated packuments. With no full-cache
/// directory the resolver must still request the full document, or every
/// version looks old enough to pass the `minimumReleaseAge` cutoff.
#[tokio::test]
async fn minimum_release_age_without_full_cache_requests_full_packument() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut full = make_packument("foo", &["1.0.0", "1.1.0"], "1.1.0");
    full.time
        .insert("1.0.0".to_string(), "2018-05-30T00:00:00.000Z".to_string());
    full.time
        .insert("1.1.0".to_string(), "2999-01-01T00:00:00.000Z".to_string());
    let full_body = serde_json::to_vec(&full).unwrap();
    let mut corgi = full.clone();
    corgi.time.clear();
    let corgi_body = serde_json::to_vec(&corgi).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let (full_body, corgi_body) = (full_body.clone(), corgi_body.clone());
            tokio::spawn(async move {
                let mut buf = [0_u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                let body = if request.contains("application/vnd.npm.install-v1+json") {
                    &corgi_body
                } else {
                    &full_body
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                socket.write_all(body).await.unwrap();
            });
        }
    });

    let resolve = |range: &'static str, strict: bool| {
        let registry = registry.clone();
        async move {
            let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
            let mut resolver =
                Resolver::new(client).with_minimum_release_age(Some(MinimumReleaseAge {
                    minutes: 60,
                    strict,
                    ..Default::default()
                }));
            let mut manifest = PackageJson::default();
            manifest
                .dependencies
                .insert("foo".to_string(), range.to_string());
            resolver.resolve(&manifest, None).await
        }
    };

    let graph = resolve("^1.0.0", false).await.unwrap();
    assert!(graph_has_package(&graph, "foo", "1.0.0"));
    assert!(!graph_has_package(&graph, "foo", "1.1.0"));
    assert!(resolve("1.1.0", true).await.is_err());
    server.abort();
}

#[tokio::test]
async fn minimum_release_age_compacts_exact_optional_platform_history() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut packument = make_packument("darwin-only", &["1.0.0"], "1.0.0");
    packument
        .time
        .insert("1.0.0".to_string(), "2024-01-01T00:00:00.000Z".to_string());
    let mut exact = packument.versions["1.0.0"].clone();
    let unsupported_os = if cfg!(target_os = "macos") {
        "linux"
    } else {
        "darwin"
    };
    exact.os = vec![unsupported_os.to_string()];
    packument.versions.insert("1.0.0".to_string(), exact);
    let full_body = serde_json::to_vec(&packument).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let exact_requests = Arc::new(AtomicUsize::new(0));
    let full_requests = Arc::new(AtomicUsize::new(0));
    let server = {
        let exact_requests = exact_requests.clone();
        let full_requests = full_requests.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let full_body = full_body.clone();
                let exact_requests = exact_requests.clone();
                let full_requests = full_requests.clone();
                tokio::spawn(async move {
                    let mut buf = [0_u8; 2048];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let path = std::str::from_utf8(&buf[..n])
                        .ok()
                        .and_then(|request| request.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let body = if path.ends_with("/1.0.0") {
                        exact_requests.fetch_add(1, Ordering::Relaxed);
                        full_body.clone()
                    } else {
                        full_requests.fetch_add(1, Ordering::Relaxed);
                        full_body
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                    socket.write_all(&body).await.unwrap();
                });
            }
        })
    };

    let base = std::env::temp_dir().join(format!(
        "aube-resolver-exact-optional-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(base.join("packuments")).unwrap();
    std::fs::create_dir_all(base.join("packuments-full")).unwrap();

    let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
    let mut resolver = Resolver::new(client)
        .with_packument_cache(base.join("packuments"))
        .with_packument_full_cache(base.join("packuments-full"))
        .with_minimum_release_age(Some(MinimumReleaseAge {
            minutes: 60,
            ..Default::default()
        }));
    let mut manifest = PackageJson::default();
    manifest
        .optional_dependencies
        .insert("darwin-only".to_string(), "1.0.0".to_string());

    let graph = resolver.resolve(&manifest, None).await.unwrap();

    assert!(!graph_has_package(&graph, "darwin-only", "1.0.0"));
    assert_eq!(
        exact_requests.load(Ordering::Relaxed),
        0,
        "the compact path must not make a second exact-version request"
    );
    assert_eq!(full_requests.load(Ordering::Relaxed), 1);
    assert_eq!(
        resolver.cache["darwin-only"].versions.len(),
        1,
        "the full history must not be retained in the resolver cache"
    );
    assert_eq!(
        graph.skipped_optional_dependencies["."]["darwin-only"],
        "1.0.0"
    );

    server.abort();
    let _ = std::fs::remove_dir_all(base);
}

#[tokio::test]
async fn compact_fetch_augments_stale_full_cache_with_exact_optional_version() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut stale = make_packument("fresh-optional", &["1.0.0"], "1.0.0");
    stale
        .time
        .insert("1.0.0".to_string(), "2024-01-01T00:00:00.000Z".to_string());
    let mut fresh = make_packument("fresh-optional", &["1.0.0", "2.0.0"], "2.0.0");
    for version in fresh.versions.keys() {
        fresh
            .time
            .insert(version.clone(), "2024-01-01T00:00:00.000Z".to_string());
    }
    let body = serde_json::to_vec(&fresh).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let requests = Arc::new(AtomicUsize::new(0));
    let server = {
        let requests = requests.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let body = body.clone();
                requests.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    let mut buf = [0_u8; 2048];
                    let _ = socket.read(&mut buf).await;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                    socket.write_all(&body).await.unwrap();
                });
            }
        })
    };

    let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
    let mut resolver = Resolver::new(client).with_minimum_release_age(Some(MinimumReleaseAge {
        minutes: 60,
        ..Default::default()
    }));
    resolver
        .cache
        .insert("fresh-optional".to_string(), stale.into());
    let mut manifest = PackageJson::default();
    manifest
        .optional_dependencies
        .insert("fresh-optional".to_string(), "2.0.0".to_string());

    let graph = resolver.resolve(&manifest, None).await.unwrap();

    assert!(graph_has_package(&graph, "fresh-optional", "2.0.0"));
    assert_eq!(requests.load(Ordering::Relaxed), 1);
    server.abort();
}

async fn resolve_compact_same_name_collision(
    second_is_optional_exact: bool,
) -> (LockfileGraph, usize) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut compact_parent = make_packument("compact-parent", &["1.0.0"], "1.0.0");
    compact_parent
        .versions
        .get_mut("1.0.0")
        .unwrap()
        .optional_dependencies
        .insert("shared-child".to_string(), "1.0.0".to_string());

    let mut other_parent = make_packument("other-parent", &["1.0.0"], "1.0.0");
    let other = other_parent.versions.get_mut("1.0.0").unwrap();
    if second_is_optional_exact {
        other
            .optional_dependencies
            .insert("shared-child".to_string(), "2.0.0".to_string());
    } else {
        other
            .dependencies
            .insert("shared-child".to_string(), "^2.0.0".to_string());
    }

    let mut shared = make_packument("shared-child", &["1.0.0", "2.0.0"], "2.0.0");
    for packument in [&mut compact_parent, &mut other_parent, &mut shared] {
        for version in packument.versions.keys() {
            packument
                .time
                .insert(version.clone(), "2024-01-01T00:00:00.000Z".to_string());
        }
    }

    let bodies = Arc::new(std::collections::HashMap::from([
        (
            "compact-parent".to_string(),
            serde_json::to_vec(&compact_parent).unwrap(),
        ),
        (
            "other-parent".to_string(),
            serde_json::to_vec(&other_parent).unwrap(),
        ),
        (
            "shared-child".to_string(),
            serde_json::to_vec(&shared).unwrap(),
        ),
    ]));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let shared_requests = Arc::new(AtomicUsize::new(0));
    let server = {
        let shared_requests = shared_requests.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let bodies = bodies.clone();
                let shared_requests = shared_requests.clone();
                tokio::spawn(async move {
                    let mut buf = [0_u8; 4096];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let path = std::str::from_utf8(&buf[..n])
                        .ok()
                        .and_then(|request| request.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let name = path.trim_start_matches('/').split('/').next().unwrap_or("");
                    let Some(body) = bodies.get(name) else {
                        socket
                            .write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n")
                            .await
                            .unwrap();
                        return;
                    };
                    if name == "shared-child" {
                        shared_requests.fetch_add(1, Ordering::Relaxed);
                    }
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                    socket.write_all(body).await.unwrap();
                });
            }
        })
    };

    let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
    let mut resolver = Resolver::new(client).with_minimum_release_age(Some(MinimumReleaseAge {
        minutes: 60,
        ..Default::default()
    }));
    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("compact-parent".to_string(), "1.0.0".to_string());
    manifest
        .dependencies
        .insert("other-parent".to_string(), "1.0.0".to_string());

    let graph = resolver.resolve(&manifest, None).await.unwrap();
    let request_count = shared_requests.load(Ordering::Relaxed);
    server.abort();
    (graph, request_count)
}

#[tokio::test]
async fn compact_fetch_keeps_two_exact_optional_versions_for_one_name() {
    let (graph, requests) = resolve_compact_same_name_collision(true).await;

    assert!(graph_has_package(&graph, "shared-child", "1.0.0"));
    assert!(graph_has_package(&graph, "shared-child", "2.0.0"));
    assert_eq!(requests, 2, "each exact version needs one compact fetch");
}

#[tokio::test]
async fn compact_fetch_does_not_suppress_same_name_range_fetch() {
    let (graph, requests) = resolve_compact_same_name_collision(false).await;

    assert!(graph_has_package(&graph, "shared-child", "1.0.0"));
    assert!(graph_has_package(&graph, "shared-child", "2.0.0"));
    assert_eq!(requests, 2, "the exact and full fetches must both run");
}

#[tokio::test]
async fn failed_exact_optional_version_does_not_suppress_sibling_version() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut first_parent = make_packument("first-parent", &["1.0.0"], "1.0.0");
    first_parent
        .versions
        .get_mut("1.0.0")
        .unwrap()
        .optional_dependencies
        .insert("shared-child".to_string(), "1.0.0".to_string());
    let mut second_parent = make_packument("second-parent", &["1.0.0"], "1.0.0");
    second_parent
        .versions
        .get_mut("1.0.0")
        .unwrap()
        .optional_dependencies
        .insert("shared-child".to_string(), "2.0.0".to_string());
    let mut shared = make_packument("shared-child", &["1.0.0", "2.0.0"], "2.0.0");
    for packument in [&mut first_parent, &mut second_parent, &mut shared] {
        for version in packument.versions.keys() {
            packument
                .time
                .insert(version.clone(), "2024-01-01T00:00:00.000Z".to_string());
        }
    }

    let bodies = Arc::new(std::collections::HashMap::from([
        (
            "first-parent".to_string(),
            serde_json::to_vec(&first_parent).unwrap(),
        ),
        (
            "second-parent".to_string(),
            serde_json::to_vec(&second_parent).unwrap(),
        ),
    ]));
    let shared_body = serde_json::to_vec(&shared).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let shared_requests = Arc::new(AtomicUsize::new(0));
    let server = {
        let shared_requests = Arc::clone(&shared_requests);
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let bodies = Arc::clone(&bodies);
                let shared_body = shared_body.clone();
                let shared_requests = Arc::clone(&shared_requests);
                tokio::spawn(async move {
                    let mut buf = [0_u8; 4096];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let path = std::str::from_utf8(&buf[..n])
                        .ok()
                        .and_then(|request| request.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let name = path.trim_start_matches('/').split('/').next().unwrap_or("");
                    if name == "shared-child" {
                        let request = shared_requests.fetch_add(1, Ordering::Relaxed) + 1;
                        if request <= 2 {
                            socket
                                .write_all(
                                    b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                                )
                                .await
                                .unwrap();
                            return;
                        }
                        let response = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                            shared_body.len()
                        );
                        socket.write_all(response.as_bytes()).await.unwrap();
                        socket.write_all(&shared_body).await.unwrap();
                        return;
                    }
                    let Some(body) = bodies.get(name) else {
                        socket
                            .write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n")
                            .await
                            .unwrap();
                        return;
                    };
                    if name == "second-parent" {
                        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), async {
                            while shared_requests.load(Ordering::Relaxed) < 2 {
                                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                            }
                        })
                        .await;
                    }
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                    socket.write_all(body).await.unwrap();
                });
            }
        })
    };

    let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
    let mut resolver = Resolver::new(client).with_minimum_release_age(Some(MinimumReleaseAge {
        minutes: 60,
        ..Default::default()
    }));
    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("first-parent".to_string(), "1.0.0".to_string());
    manifest
        .dependencies
        .insert("second-parent".to_string(), "1.0.0".to_string());

    let graph = resolver.resolve(&manifest, None).await.unwrap();

    assert!(
        !graph_has_package(&graph, "shared-child", "1.0.0"),
        "unexpected packages after {} shared requests: {:?}",
        shared_requests.load(Ordering::Relaxed),
        graph.packages.keys().collect::<Vec<_>>()
    );
    assert!(graph_has_package(&graph, "shared-child", "2.0.0"));
    assert_eq!(shared_requests.load(Ordering::Relaxed), 3);
    server.abort();
}

/// Regression: when both `minimumReleaseAge` and `trustPolicy=NoDowngrade`
/// are active, the resolver must use a full packument with `time`;
/// using an abbreviated corgi packument would make the trust check fail
/// with a spurious `TrustCheckMissingTime` for every version. Reported
/// by Cursor Bugbot on PR #333.
#[tokio::test]
async fn trust_policy_disables_minimum_release_age_short_circuit() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Two packument bodies sharing one name. The corgi body (served to
    // requests carrying the corgi Accept header) has an empty `time`
    // map — exactly what a real npmjs.org corgi response looks like.
    // The full body has the same versions but a populated `time` map.
    // The resolver should go straight to the full fetch, the trust
    // check should see a populated `time`, find no prior versions to
    // compare against, and resolve cleanly.
    let mut corgi = make_packument("foo", &["1.0.0"], "1.0.0");
    corgi.modified = Some("2024-01-01T00:00:00.000Z".to_string());
    let corgi_body = serde_json::to_vec(&corgi).unwrap();

    let mut full = make_packument("foo", &["1.0.0"], "1.0.0");
    full.modified = Some("2024-01-01T00:00:00.000Z".to_string());
    full.time
        .insert("1.0.0".to_string(), "2024-01-01T00:00:00.000Z".to_string());
    let full_body = serde_json::to_vec(&full).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let corgi_body = corgi_body.clone();
            let full_body = full_body.clone();
            tokio::spawn(async move {
                let mut buf = vec![0_u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]);
                let body = if request.contains("application/vnd.npm.install-v1+json") {
                    corgi_body
                } else {
                    full_body
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                socket.write_all(&body).await.unwrap();
            });
        }
    });

    let base = std::env::temp_dir().join(format!(
        "aube-resolver-trust-mra-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(base.join("packuments")).unwrap();
    std::fs::create_dir_all(base.join("packuments-full")).unwrap();

    let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
    let policy = crate::DependencyPolicy {
        trust_policy: crate::TrustPolicy::NoDowngrade,
        ..crate::DependencyPolicy::default()
    };
    let mut resolver = Resolver::new(client)
        .with_packument_cache(base.join("packuments"))
        .with_packument_full_cache(base.join("packuments-full"))
        .with_minimum_release_age(Some(MinimumReleaseAge {
            minutes: 60,
            ..Default::default()
        }))
        .with_dependency_policy(policy);
    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("foo".to_string(), "1.0.0".to_string());

    let result = resolver.resolve(&manifest, None).await;
    assert!(
        !matches!(result, Err(Error::TrustCheckMissingTime(_))),
        "shortcircuit must be suppressed when trustPolicy=NoDowngrade — got {result:?}"
    );
    let graph = result.expect("clean resolve");
    assert!(graph_has_package(&graph, "foo", "1.0.0"));

    server.abort();
    let _ = std::fs::remove_dir_all(base);
}

#[tokio::test]
async fn trust_policy_no_downgrade_blocks_downgraded_install() {
    use aube_registry::Attestations;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Three versions of `foo`. 2.0.0 has provenance attestation;
    // 3.0.0 lost it (the supply-chain incident shape pnpm's check is
    // designed for). With trustPolicy=no-downgrade, picking 3.0.0
    // must fail with Error::TrustDowngrade.
    let mut packument = make_packument("foo", &["1.0.0", "2.0.0", "3.0.0"], "3.0.0");
    packument
        .time
        .insert("1.0.0".to_string(), "2025-01-01T00:00:00.000Z".to_string());
    packument
        .time
        .insert("2.0.0".to_string(), "2025-02-01T00:00:00.000Z".to_string());
    packument
        .time
        .insert("3.0.0".to_string(), "2025-03-01T00:00:00.000Z".to_string());
    let v2 = packument.versions.get_mut("2.0.0").unwrap();
    v2.dist.as_mut().unwrap().attestations = Some(Attestations {
        provenance: Some(serde_json::json!({
            "predicateType": "https://slsa.dev/provenance/v1"
        })),
    });
    let body = serde_json::to_vec(&packument).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let requests = Arc::new(AtomicUsize::new(0));
    let request_count = requests.clone();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            request_count.fetch_add(1, Ordering::Relaxed);
            let body = body.clone();
            tokio::spawn(async move {
                let mut buf = [0_u8; 2048];
                let _ = socket.read(&mut buf).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                socket.write_all(&body).await.unwrap();
            });
        }
    });

    let base = std::env::temp_dir().join(format!(
        "aube-resolver-trust-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(base.join("packuments")).unwrap();
    std::fs::create_dir_all(base.join("packuments-full")).unwrap();

    let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
    let policy = crate::DependencyPolicy {
        trust_policy: crate::TrustPolicy::NoDowngrade,
        ..crate::DependencyPolicy::default()
    };
    let mut resolver = Resolver::new(client)
        .with_packument_cache(base.join("packuments"))
        .with_packument_full_cache(base.join("packuments-full"))
        .with_dependency_policy(policy);
    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("foo".to_string(), "3.0.0".to_string());

    let err = resolver
        .resolve(&manifest, None)
        .await
        .expect_err("3.0.0 must be rejected as a trust downgrade");
    match err {
        Error::TrustDowngrade(d) => {
            assert_eq!(d.name, "foo");
            assert_eq!(d.picked_version, "3.0.0");
            assert_eq!(d.prior_version, "2.0.0");
            assert!(matches!(
                d.prior_evidence,
                crate::trust::TrustEvidence::Provenance
            ));
            assert!(d.current_evidence.is_none());
        }
        other => panic!("expected TrustDowngrade, got {other:?}"),
    }

    // Verify the suggested fix path actually unblocks the install.
    let mut excluded_policy = crate::DependencyPolicy {
        trust_policy: crate::TrustPolicy::NoDowngrade,
        ..crate::DependencyPolicy::default()
    };
    excluded_policy.trust_policy_exclude = crate::TrustExcludeRules::parse(["foo@3.0.0"]).unwrap();
    let mut resolver = Resolver::new(Arc::new(aube_registry::client::RegistryClient::new(
        &registry,
    )))
    .with_packument_cache(base.join("packuments"))
    .with_packument_full_cache(base.join("packuments-full"))
    .with_dependency_policy(excluded_policy);
    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("excluded version installs cleanly");
    assert!(graph_has_package(&graph, "foo", "3.0.0"));

    server.abort();
    let _ = std::fs::remove_dir_all(base);
}

#[test]
fn test_format_iso8601_known_epoch() {
    // 2024-01-01T00:00:00Z = 1704067200
    assert_eq!(
        format_iso8601_utc(1_704_067_200),
        "2024-01-01T00:00:00.000Z"
    );
    // 1970-01-01T00:00:00Z = 0
    assert_eq!(format_iso8601_utc(0), "1970-01-01T00:00:00.000Z");
}

#[test]
fn test_pick_version_cutoff_allows_missing_time_entries() {
    let packument = make_packument("foo", &["1.0.0", "1.1.0"], "1.1.0");
    // Packument has no `time` entries at all — cutoff must not
    // remove every candidate, or the resolver can never make
    // progress on abbreviated-packument registries.
    let cutoff = "2000-01-01T00:00:00.000Z";
    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        false,
        Some(cutoff),
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.version, "1.1.0");
}

#[test]
fn test_pick_version_with_deps() {
    let mut packument = make_packument("foo", &["1.0.0"], "1.0.0");
    packument
        .versions
        .get_mut("1.0.0")
        .unwrap()
        .dependencies
        .insert("bar".to_string(), "^2.0.0".to_string());

    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        false,
        None,
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.dependencies.get("bar").unwrap(), "^2.0.0");
}

fn mk_locked(
    name: &str,
    version: &str,
    deps: &[(&str, &str)],
    peer_deps: &[(&str, &str)],
) -> LockedPackage {
    let mut dependencies = BTreeMap::new();
    for (n, v) in deps {
        dependencies.insert((*n).to_string(), (*v).to_string());
    }
    let mut peer_dependencies = BTreeMap::new();
    for (n, r) in peer_deps {
        peer_dependencies.insert((*n).to_string(), (*r).to_string());
    }
    LockedPackage {
        name: name.to_string(),
        version: version.to_string(),
        integrity: None,
        dependencies,
        peer_dependencies,
        peer_dependencies_meta: BTreeMap::new(),
        dep_path: format!("{name}@{version}"),
        ..Default::default()
    }
}

// The bun writer drops a resolved peer from `dependencies` only when the
// package's declared set is known, so the peer-context pass must keep
// `declared_dependencies_known()` on the contextualized copy.
#[test]
fn apply_peer_contexts_keeps_declared_dependencies_known() {
    let react = mk_locked("react", "19.2.0", &[], &[]);
    let dom = mk_locked(
        "react-dom",
        "19.2.0",
        &[("react", "19.2.0")],
        &[("react", "^19")],
    )
    .with_declared_dependencies_known();

    let mut packages = BTreeMap::new();
    packages.insert("react@19.2.0".to_string(), react);
    packages.insert("react-dom@19.2.0".to_string(), dom);
    let importers = BTreeMap::from([(
        ".".to_string(),
        ["react", "react-dom"]
            .into_iter()
            .map(|name| DirectDep {
                name: name.to_string(),
                dep_path: format!("{name}@19.2.0"),
                dep_type: DepType::Production,
                specifier: Some("19.2.0".to_string()),
            })
            .collect(),
    )]);
    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let out = apply_peer_contexts(graph, &PeerContextOptions::default())
        .expect("test graph should converge");

    let dom = &out.packages["react-dom@19.2.0(react@19.2.0)"];
    assert!(dom.declared_dependencies_known());
}

fn graph_has_package(graph: &LockfileGraph, name: &str, version: &str) -> bool {
    graph
        .packages
        .values()
        .any(|pkg| pkg.name == name && pkg.version == version)
}

// Regression guard for the cycle-break branch in `visit_peer_context`
// flagged by greptile on #40. Two packages peer-depend on each other:
//
//     a@1.0.0 -> dep=b@1.0.0, peer=b@^1
//     b@1.0.0 -> dep=a@1.0.0, peer=a@^1
//
// Starting the DFS from importer root `a`, we should:
//   1. Visit `a`, recurse into `b`
//   2. Visit `b`, recurse into `a` (cycle hit — `visiting` guard fires)
//   3. Cycle branch returns `a`'s contextualized dep_path WITHOUT
//      waiting for the in-progress insertion to land
//   4. `b` completes, gets inserted
//   5. `a` completes, gets inserted
//
// By the time the function returns, every dep_path referenced from
// any `dependencies` tail must exist as a key in `out_packages`.
#[test]
fn apply_peer_contexts_handles_mutual_peer_cycle() {
    let a = mk_locked("a", "1.0.0", &[("b", "1.0.0")], &[("b", "^1")]);
    let b = mk_locked("b", "1.0.0", &[("a", "1.0.0")], &[("a", "^1")]);

    let mut packages = BTreeMap::new();
    packages.insert("a@1.0.0".to_string(), a);
    packages.insert("b@1.0.0".to_string(), b);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "a".to_string(),
            dep_path: "a@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );

    let canonical = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let out = apply_peer_contexts(canonical, &PeerContextOptions::default())
        .expect("test graph should converge");

    // Both packages got contextualized dep_paths with each other's
    // resolved version baked in.
    let a_key = "a@1.0.0(b@1.0.0)";
    let b_key = "b@1.0.0(a@1.0.0)";
    assert!(
        out.packages.contains_key(a_key),
        "expected {a_key} in {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
    assert!(
        out.packages.contains_key(b_key),
        "expected {b_key} in {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );

    // Every referenced dependency tail resolves to a real entry in
    // out_packages — the cycle-break branch didn't leak a dangling
    // reference.
    for pkg in out.packages.values() {
        for (child_name, child_tail) in &pkg.dependencies {
            let child_key = format!("{child_name}@{child_tail}");
            assert!(
                out.packages.contains_key(&child_key),
                "dangling dep_path {child_key} referenced from {}",
                pkg.dep_path
            );
        }
    }

    // Importer's direct dep now points at the contextualized `a`.
    let root = out.importers.get(".").unwrap();
    assert_eq!(root.len(), 1);
    assert_eq!(root[0].dep_path, a_key);
}

// When a declared peer has its own resolved peers, the outer
// package's suffix must carry the *nested* form — this is what
// pnpm writes for React ecosystem projects where
// `@testing-library/react` peers on both `react` and `react-dom`,
// and `react-dom` itself peers on `react`. The expected snapshot
// key is `@testing-library/react@14(react@18)(react-dom@18(react@18))`.
//
// This test uses a simplified three-package fixture
// (consumer → adapter → core) where `core` is only a peer and
// `adapter` peers on `core`. The `consumer` peers on both and
// should serialize the `adapter` entry in its suffix with the
// nested `(core@...)` tail.
#[test]
fn apply_peer_contexts_produces_nested_peer_suffixes() {
    // consumer declares peers [adapter, core]. adapter declares
    // peer [core]. core has no deps or peers.
    let mut consumer = mk_locked(
        "consumer",
        "1.0.0",
        &[("adapter", "1.0.0"), ("core", "1.0.0")],
        &[("adapter", "^1"), ("core", "^1")],
    );
    consumer.dep_path = "consumer@1.0.0".to_string();

    let mut adapter = mk_locked("adapter", "1.0.0", &[("core", "1.0.0")], &[("core", "^1")]);
    adapter.dep_path = "adapter@1.0.0".to_string();

    let core = mk_locked("core", "1.0.0", &[], &[]);

    let mut packages = BTreeMap::new();
    packages.insert("consumer@1.0.0".to_string(), consumer);
    packages.insert("adapter@1.0.0".to_string(), adapter);
    packages.insert("core@1.0.0".to_string(), core);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "consumer".to_string(),
            dep_path: "consumer@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let out = apply_peer_contexts(graph, &PeerContextOptions::default())
        .expect("test graph should converge");

    // adapter's standalone key should have just its own peer (core).
    assert!(
        out.packages.contains_key("adapter@1.0.0(core@1.0.0)"),
        "expected nested adapter variant: {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );

    // consumer's key should reference adapter's NESTED tail, i.e.
    // `(adapter@1.0.0(core@1.0.0))(core@1.0.0)` — that's the pnpm
    // byte-identical shape.
    let consumer_key = "consumer@1.0.0(adapter@1.0.0(core@1.0.0))(core@1.0.0)";
    assert!(
        out.packages.contains_key(consumer_key),
        "expected nested consumer key {consumer_key} in {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );

    // Every referenced dependency tail must resolve to a real entry.
    for pkg in out.packages.values() {
        for (child_name, child_tail) in &pkg.dependencies {
            let child_key = format!("{child_name}@{child_tail}");
            assert!(
                out.packages.contains_key(&child_key),
                "dangling dep_path {child_key} referenced from {}",
                pkg.dep_path
            );
        }
    }
}

// Repro for the johnpyp/aube-vite-peer-variant case: a workspace
// importer pins a peer version that DOESN'T satisfy a sibling's
// declared peer range, while the workspace ROOT pins a satisfying
// one. The peer context must follow node_modules-resolution order
// — closest-ancestor-wins, even when its version misses the range
// — and emit an unmet-peer warning rather than reaching past the
// importer to grab a more-distant matching version. Matches what
// pnpm and bun produce for the same shape.
#[test]
fn apply_peer_contexts_prefers_incompatible_ancestor_over_root() {
    // consumer peers on dep@^5. Workspace `app` directly depends on
    // BOTH consumer and dep@8 (out of range). Root pins dep@5 (in
    // range). The expected pick is the closest provider — `app`'s
    // dep@8 — not root's dep@5.
    let mut consumer = mk_locked("consumer", "1.0.0", &[], &[("dep", "^5")]);
    consumer.dep_path = "consumer@1.0.0".to_string();
    let dep5 = mk_locked("dep", "5.0.0", &[], &[]);
    let dep8 = mk_locked("dep", "8.0.0", &[], &[]);

    let mut packages = BTreeMap::new();
    packages.insert("consumer@1.0.0".to_string(), consumer);
    packages.insert("dep@5.0.0".to_string(), dep5);
    packages.insert("dep@8.0.0".to_string(), dep8);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "dep".to_string(),
            dep_path: "dep@5.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("5.0.0".to_string()),
        }],
    );
    importers.insert(
        "packages/app".to_string(),
        vec![
            DirectDep {
                name: "consumer".to_string(),
                dep_path: "consumer@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("^1".to_string()),
            },
            DirectDep {
                name: "dep".to_string(),
                dep_path: "dep@8.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("8.0.0".to_string()),
            },
        ],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let out = apply_peer_contexts(graph, &PeerContextOptions::default())
        .expect("test graph should converge");

    // consumer must follow `app`'s dep@8 (its actual node_modules
    // sibling), even though dep@8 doesn't satisfy `^5`.
    assert!(
        out.packages.contains_key("consumer@1.0.0(dep@8.0.0)"),
        "consumer must pick app's incompatible dep@8 over root's compatible dep@5: {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
    assert!(
        !out.packages.contains_key("consumer@1.0.0(dep@5.0.0)"),
        "consumer was incorrectly pinned to root's dep@5: {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );

    // detect_unmet_peers should flag the mismatch so the CLI prints
    // a warning, matching pnpm/bun behavior.
    let unmet = detect_unmet_peers(&out);
    assert!(
        unmet
            .iter()
            .any(|u| u.peer_name == "dep" && u.found.as_deref() == Some("8.0.0")),
        "expected unmet-peer warning for consumer's dep peer: {unmet:?}"
    );
}

// Per-peer-range cross-subtree satisfaction: two sibling packages
// that declare peer react with INCOMPATIBLE ranges should each
// end up pinned to the version satisfying their own range, even
// if an ancestor scope carries the wrong version. This is pnpm's
// "duplicate package per peer context" behavior.
//
// The fixture mirrors the real React/Testing-Library case: the
// user pins `react@17` at the root (which is what the hoist
// propagates into every child's ancestor scope), but a sibling
// dep declares `peer react: ^18`. That sibling must resolve to
// `react@18.x`, not `react@17`.
#[test]
fn apply_peer_contexts_per_range_satisfaction() {
    // consumer17 wants react@^17. consumer18 wants react@^18.
    // Both peer on react. The graph has BOTH versions in play
    // (the BFS resolver already emits both when the ranges
    // conflict — see `resolved_versions` dedupe logic).
    let mut consumer17 = mk_locked(
        "consumer17",
        "1.0.0",
        &[("react", "17.0.2")],
        &[("react", "^17")],
    );
    consumer17.dep_path = "consumer17@1.0.0".to_string();

    let mut consumer18 = mk_locked(
        "consumer18",
        "1.0.0",
        &[("react", "18.2.0")],
        &[("react", "^18")],
    );
    consumer18.dep_path = "consumer18@1.0.0".to_string();

    let react17 = mk_locked("react", "17.0.2", &[], &[]);
    let react18 = mk_locked("react", "18.2.0", &[], &[]);

    let mut packages = BTreeMap::new();
    packages.insert("consumer17@1.0.0".to_string(), consumer17);
    packages.insert("consumer18@1.0.0".to_string(), consumer18);
    packages.insert("react@17.0.2".to_string(), react17);
    packages.insert("react@18.2.0".to_string(), react18);

    // Importer has BOTH consumers plus react@17 hoisted (the hoist
    // pass picks the first-encountered version, matching what
    // happens live when a user pins the older version).
    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![
            DirectDep {
                name: "consumer17".to_string(),
                dep_path: "consumer17@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("^1".to_string()),
            },
            DirectDep {
                name: "consumer18".to_string(),
                dep_path: "consumer18@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("^1".to_string()),
            },
            DirectDep {
                name: "react".to_string(),
                dep_path: "react@17.0.2".to_string(),
                dep_type: DepType::Production,
                specifier: Some("^17".to_string()),
            },
        ],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let out = apply_peer_contexts(graph, &PeerContextOptions::default())
        .expect("test graph should converge");

    // consumer17 should be suffixed with react@17 (satisfies ^17).
    assert!(
        out.packages.contains_key("consumer17@1.0.0(react@17.0.2)"),
        "consumer17 must pick react@17: {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
    // consumer18 must NOT reuse the root's react@17.0.2 — its own
    // declared range `^18` rejects it, so the peer-context pass
    // should fall back to the BFS-resolved react@18.2.0.
    assert!(
        out.packages.contains_key("consumer18@1.0.0(react@18.2.0)"),
        "consumer18 must fall back to react@18: {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
    // And specifically must NOT have been glued to react@17 just
    // because the ancestor scope happened to have it.
    assert!(
        !out.packages.contains_key("consumer18@1.0.0(react@17.0.2)"),
        "consumer18 was incorrectly pinned to react@17: {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
}

// Regression for greptile feedback on #67: the `from_graph_scan`
// fallback in `visit_peer_context` must return the full dep_path
// TAIL, not just `p.version`. On Pass 2+ of the fixed-point loop
// the input graph's keys carry peer suffixes — e.g. `react-dom`
// lives at `react-dom@18.2.0(react@18.2.0)` — and downstream
// lookups that reconstruct `format!("{name}@{tail}")` need the
// tail to match the actual key. Returning `p.version` would give
// `react-dom@18.2.0`, which Pass 2 lookups would miss, silently
// dropping the peer from `new_dependencies`.
//
// The scenario: consumer peers on a package (helper) whose own
// peer context already exists in the graph's suffixed form.
// Neither ancestor scope nor the consumer's own `pkg.dependencies`
// has helper (so the scan path is actually reached), forcing
// `from_graph_scan` to be the resolution source. The resulting
// `consumer` entry must reference the suffixed `helper` tail.
#[test]
fn from_graph_scan_returns_full_dep_path_tail() {
    // helper@1.0.0 has its own peer `core`. `consumer` peers on
    // helper but has no entry for it in its `pkg.dependencies`,
    // so the scan is the only resolution source.
    let mut consumer = mk_locked("consumer", "1.0.0", &[], &[("helper", "^1")]);
    consumer.dep_path = "consumer@1.0.0".to_string();

    // `helper@1.0.0(core@1.0.0)` — already contextualized as it
    // would be after one iteration of the fixed-point loop.
    let mut helper = mk_locked("helper", "1.0.0", &[("core", "1.0.0")], &[("core", "^1")]);
    helper.dep_path = "helper@1.0.0(core@1.0.0)".to_string();

    let mut core = mk_locked("core", "1.0.0", &[], &[]);
    core.dep_path = "core@1.0.0".to_string();

    let mut packages = BTreeMap::new();
    packages.insert("consumer@1.0.0".to_string(), consumer);
    packages.insert("helper@1.0.0(core@1.0.0)".to_string(), helper);
    packages.insert("core@1.0.0".to_string(), core);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "consumer".to_string(),
            dep_path: "consumer@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let out = apply_peer_contexts(graph, &PeerContextOptions::default())
        .expect("test graph should converge");

    // consumer's key must reference helper with its CONTEXTUALIZED
    // tail. Returning `p.version` would have produced
    // `consumer@1.0.0(helper@1.0.0)` and then silently dropped
    // `helper` from new_dependencies when the lookup missed.
    assert!(
        out.packages
            .contains_key("consumer@1.0.0(helper@1.0.0(core@1.0.0))"),
        "consumer must reference helper's contextualized tail: {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );

    // And consumer.new_dependencies[helper] must be a non-dangling
    // reference into out_packages.
    let consumer_out = out
        .packages
        .get("consumer@1.0.0(helper@1.0.0(core@1.0.0))")
        .unwrap();
    let helper_tail = consumer_out
        .dependencies
        .get("helper")
        .expect("consumer must wire helper as a dep");
    assert_eq!(helper_tail, "1.0.0(core@1.0.0)");
    let helper_key = format!("helper@{helper_tail}");
    assert!(
        out.packages.contains_key(&helper_key),
        "consumer.dependencies[helper] must resolve to an existing package key"
    );
}

// `dedupe-peer-dependents=true` (the pnpm default) should collapse
// two importer dependents that peer on the same name and resolve
// to the same peer version into a single variant. Here two
// consumers (consumer-a, consumer-b) both peer on react and both
// end up with react@18.0.0 — the peer-context pass should emit a
// single canonical consumer-a key and a single canonical
// consumer-b key, but crucially when two *different ancestor
// subtrees* pin the same peer version we still collapse to one
// variant rather than keeping one per subtree.
#[test]
fn dedupe_peer_dependents_merges_equivalent_subtrees() {
    // Two sibling middle packages that each peer on react. The
    // importer has react@18.0.0 available, and the middle
    // packages' shared declared peer range (^18) would match.
    // Without dedupe-peer-dependents, the outer fixed-point loop
    // can emit duplicate variants for the same peer resolution
    // when the middle packages are reached via different sibling
    // paths. With the flag on, `dedupe_peer_variants` merges them.
    let mut consumer_a = mk_locked(
        "consumer",
        "1.0.0",
        &[("react", "18.0.0")],
        &[("react", "^18")],
    );
    consumer_a.dep_path = "consumer@1.0.0".to_string();
    let react = mk_locked("react", "18.0.0", &[], &[]);

    let mut packages = BTreeMap::new();
    // Seed two peer-suffixed keys manually to simulate mid-fixpoint
    // state where distinct subtrees produced the same peer
    // resolution. The dedupe pass should merge them.
    packages.insert(
        "consumer@1.0.0(react@18.0.0)".to_string(),
        LockedPackage {
            dep_path: "consumer@1.0.0(react@18.0.0)".to_string(),
            dependencies: {
                let mut m = BTreeMap::new();
                m.insert("react".to_string(), "18.0.0".to_string());
                m
            },
            ..consumer_a.clone()
        },
    );
    // A second variant with identical peer resolution but a
    // different suffix encoding — simulating a stale subtree from
    // an earlier fixpoint iteration.
    let mut variant = consumer_a.clone();
    variant.dep_path = "consumer@1.0.0(react@18.0.0)(react@18.0.0)".to_string();
    variant
        .dependencies
        .insert("react".to_string(), "18.0.0".to_string());
    packages.insert(
        "consumer@1.0.0(react@18.0.0)(react@18.0.0)".to_string(),
        variant,
    );
    packages.insert("react@18.0.0".to_string(), react);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "consumer".to_string(),
            dep_path: "consumer@1.0.0(react@18.0.0)(react@18.0.0)".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let out = dedupe_peer_variants(graph);

    // Only one consumer variant should survive — the
    // lexicographically smallest key.
    let consumer_keys: Vec<_> = out
        .packages
        .keys()
        .filter(|k| k.starts_with("consumer@"))
        .collect();
    assert_eq!(
        consumer_keys.len(),
        1,
        "expected single canonical consumer variant after dedupe, got: {:?}",
        consumer_keys
    );
    assert_eq!(
        consumer_keys[0], "consumer@1.0.0(react@18.0.0)",
        "canonical should be lex-smallest key"
    );

    // Importer reference was rewritten to the canonical dep_path.
    let root = out.importers.get(".").unwrap();
    assert_eq!(root[0].dep_path, "consumer@1.0.0(react@18.0.0)");
}

// `dedupe-peer-dependents=false` should preserve every distinct
// peer-suffixed variant, even when they would merge under the
// default `true` setting. `apply_peer_contexts` is the only call
// gated by the flag, so the meaningful assertion is that calling
// `dedupe_peer_variants` explicitly merges the two variants, and
// skipping the call (the flag-off codepath) leaves both intact.
#[test]
fn dedupe_peer_dependents_disabled_keeps_variants() {
    let consumer_a = mk_locked(
        "consumer",
        "1.0.0",
        &[("react", "18.0.0")],
        &[("react", "^18")],
    );
    let react = mk_locked("react", "18.0.0", &[], &[]);

    let mut packages = BTreeMap::new();
    packages.insert(
        "consumer@1.0.0(react@18.0.0)".to_string(),
        LockedPackage {
            dep_path: "consumer@1.0.0(react@18.0.0)".to_string(),
            dependencies: {
                let mut m = BTreeMap::new();
                m.insert("react".to_string(), "18.0.0".to_string());
                m
            },
            ..consumer_a.clone()
        },
    );
    let mut variant = consumer_a.clone();
    variant.dep_path = "consumer@1.0.0(react@18.0.0)(react@18.0.0)".to_string();
    variant
        .dependencies
        .insert("react".to_string(), "18.0.0".to_string());
    packages.insert(
        "consumer@1.0.0(react@18.0.0)(react@18.0.0)".to_string(),
        variant,
    );
    packages.insert("react@18.0.0".to_string(), react);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "consumer".to_string(),
            dep_path: "consumer@1.0.0(react@18.0.0)".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };

    // Flag-off codepath: dedupe_peer_variants is never called,
    // so both variants survive untouched.
    let consumer_keys_off: Vec<_> = graph
        .packages
        .keys()
        .filter(|k| k.starts_with("consumer@"))
        .cloned()
        .collect();
    assert_eq!(
        consumer_keys_off.len(),
        2,
        "expected both variants to survive with dedupe_peer_dependents=false, got: {:?}",
        consumer_keys_off
    );

    // Flag-on codepath (for comparison): dedupe_peer_variants
    // collapses the two peer-equivalent variants into one.
    let merged = dedupe_peer_variants(graph);
    let consumer_keys_on: Vec<_> = merged
        .packages
        .keys()
        .filter(|k| k.starts_with("consumer@"))
        .cloned()
        .collect();
    assert_eq!(
        consumer_keys_on.len(),
        1,
        "expected single canonical variant with dedupe_peer_dependents=true, got: {:?}",
        consumer_keys_on
    );
}

// `dedupe-peers=true` should emit suffixes as `(version)` instead
// of `(name@version)`. The `parse_dep_path` function in
// aube-lockfile handles both forms (splits on the first `(`), so
// round-tripping the key still gives back the package name and
// canonical version.
#[test]
fn dedupe_peers_suffix_is_version_only() {
    let mut consumer = mk_locked(
        "consumer",
        "1.0.0",
        &[("react", "18.2.0")],
        &[("react", "^18")],
    );
    consumer.dep_path = "consumer@1.0.0".to_string();
    let react = mk_locked("react", "18.2.0", &[], &[]);

    let mut packages = BTreeMap::new();
    packages.insert("consumer@1.0.0".to_string(), consumer);
    packages.insert("react@18.2.0".to_string(), react);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "consumer".to_string(),
            dep_path: "consumer@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let options = PeerContextOptions {
        dedupe_peers: true,
        ..PeerContextOptions::default()
    };
    let out = apply_peer_contexts(graph, &options).expect("test graph should converge");

    // Suffix should be `(18.2.0)`, not `(react@18.2.0)`.
    assert!(
        out.packages.contains_key("consumer@1.0.0(18.2.0)"),
        "expected version-only suffix: {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
    assert!(
        !out.packages.contains_key("consumer@1.0.0(react@18.2.0)"),
        "name-based suffix should not appear under dedupe-peers=true"
    );
}

// `resolve-peers-from-workspace-root=true` should satisfy an
// unresolved peer from the root importer's direct deps BEFORE the
// graph-wide scan tier. Fixture: workspace importer `packages/app`
// directly depends on `consumer`, which peers on react@>=17.
// `packages/app` itself has no react in its deps. Root importer
// pins `react@17.0.2`; the graph also contains `react@18.2.0`
// reachable via some other path. Because ancestor_scope for
// consumer is built from `packages/app`'s direct deps (NOT root's),
// react is missing from the ancestor chain — so only the
// root-tier and graph-scan tiers can satisfy it, and they resolve
// to different versions. Paired on/off assertions distinguish
// which tier ran.
#[test]
fn resolve_peers_from_workspace_root_prefers_root() {
    let build_graph = || {
        let mut consumer = mk_locked("consumer", "1.0.0", &[], &[("react", ">=17")]);
        consumer.dep_path = "consumer@1.0.0".to_string();
        let react17 = mk_locked("react", "17.0.2", &[], &[]);
        let react18 = mk_locked("react", "18.2.0", &[], &[]);

        let mut packages = BTreeMap::new();
        packages.insert("consumer@1.0.0".to_string(), consumer);
        packages.insert("react@17.0.2".to_string(), react17);
        packages.insert("react@18.2.0".to_string(), react18);

        let mut importers = BTreeMap::new();
        // Root importer: pins react@17.0.2. Feeds root_scope.
        importers.insert(
            ".".to_string(),
            vec![DirectDep {
                name: "react".to_string(),
                dep_path: "react@17.0.2".to_string(),
                dep_type: DepType::Production,
                specifier: Some("^17".to_string()),
            }],
        );
        // Workspace importer: depends on consumer, but does NOT
        // have react in its own direct deps. Consumer's
        // ancestor_scope therefore does not include react, forcing
        // peer resolution down to the root-or-scan tiers.
        importers.insert(
            "packages/app".to_string(),
            vec![DirectDep {
                name: "consumer".to_string(),
                dep_path: "consumer@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("^1".to_string()),
            }],
        );

        LockfileGraph {
            importers,
            packages,
            ..Default::default()
        }
    };

    let options_on = PeerContextOptions {
        resolve_from_workspace_root: true,
        ..PeerContextOptions::default()
    };
    let out_on =
        apply_peer_contexts(build_graph(), &options_on).expect("test graph should converge");
    assert!(
        out_on.packages.contains_key("consumer@1.0.0(react@17.0.2)"),
        "with flag on, consumer should resolve peer from workspace root (17.0.2): {:?}",
        out_on.packages.keys().collect::<Vec<_>>()
    );

    let options_off = PeerContextOptions {
        resolve_from_workspace_root: false,
        ..PeerContextOptions::default()
    };
    let out_off =
        apply_peer_contexts(build_graph(), &options_off).expect("test graph should converge");
    assert!(
        out_off
            .packages
            .contains_key("consumer@1.0.0(react@18.2.0)"),
        "with flag off, consumer should fall through to graph-wide scan (18.2.0): {:?}",
        out_off.packages.keys().collect::<Vec<_>>()
    );
}

// Mutual-peer cycle fixture with `dedupe-peers=true` should still
// converge without hitting MAX_ITERATIONS. The cycle-break
// handling in `contains_canonical_back_ref` uses the `name@version`
// form of the canonical base, but when `dedupe_peers=true` the
// suffix uses just `version` — the check still succeeds because
// nested tails reach back to the same `canonical_base` computed
// from the input key (which is still `name@version`).
#[test]
fn dedupe_peers_cycle_break_still_converges() {
    let a = mk_locked("a", "1.0.0", &[("b", "1.0.0")], &[("b", "^1")]);
    let b = mk_locked("b", "1.0.0", &[("a", "1.0.0")], &[("a", "^1")]);

    let mut packages = BTreeMap::new();
    packages.insert("a@1.0.0".to_string(), a);
    packages.insert("b@1.0.0".to_string(), b);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "a".to_string(),
            dep_path: "a@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );

    let canonical = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let options = PeerContextOptions {
        dedupe_peers: true,
        ..PeerContextOptions::default()
    };
    let out = apply_peer_contexts(canonical, &options).expect("test graph should converge");

    // Under dedupe_peers=true the keys collapse to version-only
    // suffixes.
    let a_key = "a@1.0.0(1.0.0)";
    let b_key = "b@1.0.0(1.0.0)";
    assert!(
        out.packages.contains_key(a_key),
        "expected {a_key} in {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
    assert!(
        out.packages.contains_key(b_key),
        "expected {b_key} in {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );

    // Every referenced dependency tail resolves to a real entry
    // — proves the cycle break didn't strand references.
    for pkg in out.packages.values() {
        for (child_name, child_tail) in &pkg.dependencies {
            let child_key = format!("{child_name}@{child_tail}");
            assert!(
                out.packages.contains_key(&child_key),
                "dangling dep_path {child_key} referenced from {}",
                pkg.dep_path
            );
        }
    }
}

// A dense web of mutually peering packages whose suffixes all exceed
// `peersSuffixMaxLength`: every suffix is hashed, and the hash of one
// member embeds the hash of the next. Run with variant dedupe off, where
// only the hash-aware cycle break can make this converge, and with the
// production default.
#[test]
fn mutual_peer_web_with_hashed_suffixes_converges() {
    const MEMBERS: usize = 8;
    let name = |i: usize| format!("m{i}");
    let mut packages = BTreeMap::new();
    for i in 0..MEMBERS {
        // Each member peers on every other member, plus a shared leaf
        // so the web has a non-cyclic base to resolve against.
        let others: Vec<String> = (0..MEMBERS).filter(|j| *j != i).map(name).collect();
        let mut deps: Vec<(&str, &str)> = others.iter().map(|n| (n.as_str(), "1.0.0")).collect();
        deps.push(("leaf", "1.0.0"));
        let mut peers: Vec<(&str, &str)> = others.iter().map(|n| (n.as_str(), "^1")).collect();
        peers.push(("leaf", "^1"));
        packages.insert(
            format!("{}@1.0.0", name(i)),
            mk_locked(&name(i), "1.0.0", &deps, &peers),
        );
    }
    packages.insert(
        "leaf@1.0.0".to_string(),
        mk_locked("leaf", "1.0.0", &[], &[]),
    );

    let direct = |dep: String| DirectDep {
        name: dep.clone(),
        dep_path: format!("{dep}@1.0.0"),
        dep_type: DepType::Production,
        specifier: Some("^1".to_string()),
    };
    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        (0..MEMBERS).map(|i| direct(name(i))).collect(),
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    for dedupe_peer_dependents in [false, true] {
        let options = PeerContextOptions {
            dedupe_peer_dependents,
            peers_suffix_max_length: 10,
            ..PeerContextOptions::default()
        };
        let out = apply_peer_contexts(graph.clone(), &options).unwrap_or_else(|e| {
            panic!("mutual peer web should converge (dedupe_peer_dependents={dedupe_peer_dependents}): {e}")
        });

        for pkg in out.packages.values() {
            for (child_name, child_tail) in &pkg.dependencies {
                let child_key = format!("{child_name}@{child_tail}");
                assert!(
                    out.packages.contains_key(&child_key),
                    "dangling dep_path {child_key} referenced from {} (dedupe_peer_dependents={dedupe_peer_dependents})",
                    pkg.dep_path
                );
            }
        }
    }
}

#[test]
fn peer_chain_deeper_than_legacy_limit_converges() {
    const CHAIN_LEN: usize = 20;
    let package_name = |index: usize| format!("package-{index:02}");
    let mut packages = BTreeMap::new();

    for index in 0..CHAIN_LEN {
        let name = package_name(index);
        let next = (index + 1 < CHAIN_LEN).then(|| package_name(index + 1));
        let dependencies = next
            .as_deref()
            .map(|next| vec![(next, "1.0.0")])
            .unwrap_or_default();
        let peer_dependencies = next
            .as_deref()
            .map(|next| vec![(next, "^1")])
            .unwrap_or_default();
        packages.insert(
            format!("{name}@1.0.0"),
            mk_locked(&name, "1.0.0", &dependencies, &peer_dependencies),
        );
    }

    let root_name = package_name(0);
    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: root_name.clone(),
            dep_path: format!("{root_name}@1.0.0"),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let out = apply_peer_contexts(graph, &PeerContextOptions::default())
        .expect("peer chains deeper than 16 packages should converge");

    for package in out.packages.values() {
        for (child_name, child_tail) in &package.dependencies {
            let child_key = format!("{child_name}@{child_tail}");
            assert!(
                out.packages.contains_key(&child_key),
                "dangling dep_path {child_key} referenced from {}",
                package.dep_path
            );
        }
    }
}

// Regression: under `dedupe-peers=true`, a package whose canonical
// version coincidentally matches a nested peer's version in an
// unrelated subtree must NOT collide. Cycle detection runs against
// the full `name@version` form during the fixed-point loop, and
// `dedupe_peer_suffixes` rewrites the suffix to version-only as a
// purely cosmetic post-pass — so A@1.0.0's cycle check against
// B's tail `2.0.0(c@1.0.0)` distinguishes "C at 1.0.0" from
// "back-ref to A at 1.0.0".
#[test]
fn dedupe_peers_no_false_positive_on_version_collision() {
    // A@1.0.0 peers on B. B@2.0.0 peers on C. C@1.0.0 has no peers.
    // A and C share version 1.0.0 but are otherwise unrelated.
    // Under `dedupe_peers=true` B's deduped tail is `(2.0.0(1.0.0))`
    // — the inner `1.0.0` is C's peer, not a back-ref to A.
    let a = mk_locked("a", "1.0.0", &[("b", "2.0.0")], &[("b", "^2")]);
    let b = mk_locked("b", "2.0.0", &[("c", "1.0.0")], &[("c", "^1")]);
    let c = mk_locked("c", "1.0.0", &[], &[]);

    let mut packages = BTreeMap::new();
    packages.insert("a@1.0.0".to_string(), a);
    packages.insert("b@2.0.0".to_string(), b);
    packages.insert("c@1.0.0".to_string(), c);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "a".to_string(),
            dep_path: "a@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let options = PeerContextOptions {
        dedupe_peers: true,
        ..PeerContextOptions::default()
    };
    let out = apply_peer_contexts(graph, &options).expect("test graph should converge");

    // A's key must carry B's full nested tail including C's peer.
    // If cycle detection false-positived on the bare version, B's
    // tail would collapse to `(2.0.0)` (dropping `(1.0.0)`) and
    // we'd see `a@1.0.0(2.0.0)` instead.
    assert!(
        out.packages.contains_key("a@1.0.0(2.0.0(1.0.0))"),
        "expected A's key to preserve B's nested peer chain: {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
    assert!(
        !out.packages.contains_key("a@1.0.0(2.0.0)"),
        "false-positive cycle break would produce the truncated form"
    );
}

// Unit test for the dedupe-peers post-pass: given a key with
// `name@version` suffix segments, produce the version-only form.
#[test]
fn apply_dedupe_peers_to_key_strips_names_in_suffix() {
    assert_eq!(
        apply_dedupe_peers_to_key("react-dom@18.2.0(react@18.2.0)"),
        "react-dom@18.2.0(18.2.0)"
    );
    assert_eq!(
        apply_dedupe_peers_to_key("a@1.0.0(b@2.0.0(c@3.0.0))"),
        "a@1.0.0(2.0.0(3.0.0))"
    );
    // No parens = no change.
    assert_eq!(apply_dedupe_peers_to_key("react@18.2.0"), "react@18.2.0");
    // Already deduped (no `name@` inside parens) = no change.
    assert_eq!(
        apply_dedupe_peers_to_key("a@1.0.0(18.2.0)"),
        "a@1.0.0(18.2.0)"
    );
}

// Regression: two peer-variant keys that differ only in which peer
// NAME they declared (but whose peer versions coincide) must not
// silently collapse into each other when `dedupe_peers=true`.
// `apply_dedupe_peers_to_key` strips peer names, so naive insertion
// into a `BTreeMap` would drop one variant. `dedupe_peer_suffixes`
// detects the collision and keeps both sides in full form.
#[test]
fn dedupe_peer_suffixes_preserves_full_form_on_name_collision() {
    // Construct two distinct variants that would collide after
    // naive suffix rewriting:
    //   consumer@1.0.0(foo@1.0.0)  and  consumer@1.0.0(bar@1.0.0)
    let consumer_foo = {
        let mut pkg = mk_locked("consumer", "1.0.0", &[("foo", "1.0.0")], &[("foo", "^1")]);
        pkg.dep_path = "consumer@1.0.0(foo@1.0.0)".to_string();
        pkg
    };
    let consumer_bar = {
        let mut pkg = mk_locked("consumer", "1.0.0", &[("bar", "1.0.0")], &[("bar", "^1")]);
        pkg.dep_path = "consumer@1.0.0(bar@1.0.0)".to_string();
        pkg
    };
    let foo = mk_locked("foo", "1.0.0", &[], &[]);
    let bar = mk_locked("bar", "1.0.0", &[], &[]);

    let mut packages = BTreeMap::new();
    packages.insert("consumer@1.0.0(foo@1.0.0)".to_string(), consumer_foo);
    packages.insert("consumer@1.0.0(bar@1.0.0)".to_string(), consumer_bar);
    packages.insert("foo@1.0.0".to_string(), foo);
    packages.insert("bar@1.0.0".to_string(), bar);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![
            DirectDep {
                name: "consumer".to_string(),
                dep_path: "consumer@1.0.0(foo@1.0.0)".to_string(),
                dep_type: DepType::Production,
                specifier: Some("^1".to_string()),
            },
            DirectDep {
                name: "consumer".to_string(),
                dep_path: "consumer@1.0.0(bar@1.0.0)".to_string(),
                dep_type: DepType::Production,
                specifier: Some("^1".to_string()),
            },
        ],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };

    let out = dedupe_peer_suffixes(graph);

    // Both variants must survive: colliding keys fall back to the
    // original full-form keys instead of silently overwriting each
    // other.
    let consumer_keys: BTreeSet<_> = out
        .packages
        .keys()
        .filter(|k| k.starts_with("consumer@"))
        .cloned()
        .collect();
    assert_eq!(
        consumer_keys.len(),
        2,
        "both consumer variants must survive collision: {consumer_keys:?}"
    );
    assert!(consumer_keys.contains("consumer@1.0.0(foo@1.0.0)"));
    assert!(consumer_keys.contains("consumer@1.0.0(bar@1.0.0)"));

    // Importer references to the full-form keys must stay pointing
    // at the preserved variants.
    let importer_keys: BTreeSet<_> = out
        .importers
        .get(".")
        .unwrap()
        .iter()
        .map(|d| d.dep_path.clone())
        .collect();
    assert!(importer_keys.contains("consumer@1.0.0(foo@1.0.0)"));
    assert!(importer_keys.contains("consumer@1.0.0(bar@1.0.0)"));
}

// Scoped packages have two `@` chars (scope prefix + version
// separator); the version separator is the rightmost one, so the
// suffix-stripper must use `rfind('@')`. Regression for a bug
// where `find('@')` returned the scope's leading `@` and produced
// malformed keys like `(types/react@18.2.0)`.
#[test]
fn apply_dedupe_peers_to_key_handles_scoped_packages() {
    assert_eq!(
        apply_dedupe_peers_to_key("consumer@1.0.0(@types/react@18.2.0)"),
        "consumer@1.0.0(18.2.0)"
    );
    // Scoped head and scoped peer.
    assert_eq!(
        apply_dedupe_peers_to_key("@foo/bar@1.0.0(@types/react@18.2.0)"),
        "@foo/bar@1.0.0(18.2.0)"
    );
    // Nested scoped peers.
    assert_eq!(
        apply_dedupe_peers_to_key("a@1.0.0(@types/react@18.2.0(@babel/core@7.0.0))"),
        "a@1.0.0(18.2.0(7.0.0))"
    );
}

// Cycle helper sanity check: a value that contains the canonical
// back-ref should be recognized only at proper boundaries, not
// inside longer version strings.
#[test]
fn contains_canonical_back_ref_respects_boundaries() {
    assert!(contains_canonical_back_ref("1.0.0(a@1.0.0)", "a@1.0.0"));
    assert!(contains_canonical_back_ref(
        "1.0.0(a@1.0.0(b@1.0.0))",
        "a@1.0.0"
    ));
    // False positive guard: "a@1.0" should NOT match inside
    // "a@1.0.5" because the following char ('.') is not a boundary.
    assert!(!contains_canonical_back_ref("1.0.0(a@1.0.5)", "a@1.0"));
    // No match when the canonical isn't inside a peer suffix at all.
    assert!(!contains_canonical_back_ref("1.0.0", "a@1.0.0"));
}

// A package whose only dep is another package that declares a peer
// should hoist that peer to the importer. The hoisted DirectDep carries
// the declared peer range as its specifier and inherits the requiring
// direct dependency's section classification.
#[test]
fn hoist_auto_installed_peers_hoists_unmet_peers_to_importer() {
    // consumer declares `peer react: ^17 || ^18` and already has
    // `react@18.2.0` wired via its auto-install dependencies map.
    let mut consumer = mk_locked(
        "consumer",
        "1.0.0",
        &[("react", "18.2.0")],
        &[("react", "^17 || ^18")],
    );
    consumer.dep_path = "consumer@1.0.0".to_string();

    let react = mk_locked("react", "18.2.0", &[], &[]);

    let mut packages = BTreeMap::new();
    packages.insert("consumer@1.0.0".to_string(), consumer);
    packages.insert("react@18.2.0".to_string(), react);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "consumer".to_string(),
            dep_path: "consumer@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let hoisted = hoist_auto_installed_peers(graph);
    let root = hoisted.importers.get(".").unwrap();

    // Sorted by name → [consumer, react].
    assert_eq!(root.len(), 2);
    assert_eq!(root[0].name, "consumer");
    assert_eq!(root[1].name, "react");
    assert_eq!(root[1].dep_path, "react@18.2.0");
    assert_eq!(root[1].dep_type, DepType::Production);
    // Specifier carries the declared peer range verbatim.
    assert_eq!(root[1].specifier.as_deref(), Some("^17 || ^18"));
}

#[test]
fn hoist_auto_installed_peers_preserves_requirer_dep_type() {
    for dep_type in [DepType::Production, DepType::Dev, DepType::Optional] {
        let mut consumer = mk_locked(
            "consumer",
            "1.0.0",
            &[("react", "18.2.0")],
            &[("react", "^18")],
        );
        consumer.dep_path = "consumer@1.0.0".to_string();

        let mut packages = BTreeMap::new();
        packages.insert("consumer@1.0.0".to_string(), consumer);
        packages.insert(
            "react@18.2.0".to_string(),
            mk_locked("react", "18.2.0", &[], &[]),
        );

        let mut importers = BTreeMap::new();
        importers.insert(
            ".".to_string(),
            vec![DirectDep {
                name: "consumer".to_string(),
                dep_path: "consumer@1.0.0".to_string(),
                dep_type,
                specifier: Some("^1".to_string()),
            }],
        );

        let graph = LockfileGraph {
            importers,
            packages,
            ..Default::default()
        };
        let hoisted = hoist_auto_installed_peers(graph);
        let root = hoisted.importers.get(".").unwrap();
        let react = root.iter().find(|dep| dep.name == "react").unwrap();
        assert_eq!(react.dep_type, dep_type);
    }
}

#[test]
fn hoist_auto_installed_peers_promotes_shared_peer_dep_type() {
    for (first_type, second_type, expected) in [
        (DepType::Dev, DepType::Optional, DepType::Production),
        (DepType::Dev, DepType::Production, DepType::Production),
        (DepType::Optional, DepType::Production, DepType::Production),
    ] {
        let first = mk_locked(
            "first",
            "1.0.0",
            &[("react", "18.2.0")],
            &[("react", "^18")],
        );
        let second = mk_locked(
            "second",
            "1.0.0",
            &[("react", "18.2.0")],
            &[("react", "^18")],
        );

        let mut packages = BTreeMap::new();
        packages.insert("first@1.0.0".to_string(), first);
        packages.insert("second@1.0.0".to_string(), second);
        packages.insert(
            "react@18.2.0".to_string(),
            mk_locked("react", "18.2.0", &[], &[]),
        );

        let mut importers = BTreeMap::new();
        importers.insert(
            ".".to_string(),
            vec![
                DirectDep {
                    name: "first".to_string(),
                    dep_path: "first@1.0.0".to_string(),
                    dep_type: first_type,
                    specifier: Some("^1".to_string()),
                },
                DirectDep {
                    name: "second".to_string(),
                    dep_path: "second@1.0.0".to_string(),
                    dep_type: second_type,
                    specifier: Some("^1".to_string()),
                },
            ],
        );

        let graph = LockfileGraph {
            importers,
            packages,
            ..Default::default()
        };
        let hoisted = hoist_auto_installed_peers(graph);
        let root = hoisted.importers.get(".").unwrap();
        let react = root.iter().find(|dep| dep.name == "react").unwrap();
        assert_eq!(react.dep_type, expected);
    }
}

// Peers declared by transitive dependencies are still resolved and
// sibling-linked by the peer-context pass, but pnpm does not expose
// them as root importer deps or top-level node_modules entries.
#[test]
fn hoist_auto_installed_peers_does_not_hoist_transitive_peers_to_importer() {
    let parent = mk_locked("parent", "1.0.0", &[("consumer", "1.0.0")], &[]);
    let consumer = mk_locked(
        "consumer",
        "1.0.0",
        &[("react", "18.2.0")],
        &[("react", "^17 || ^18")],
    );
    let react = mk_locked("react", "18.2.0", &[], &[]);

    let mut packages = BTreeMap::new();
    packages.insert("parent@1.0.0".to_string(), parent);
    packages.insert("consumer@1.0.0".to_string(), consumer);
    packages.insert("react@18.2.0".to_string(), react);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "parent".to_string(),
            dep_path: "parent@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let hoisted = hoist_auto_installed_peers(graph);
    let root = hoisted.importers.get(".").unwrap();

    assert_eq!(root.len(), 1);
    assert_eq!(root[0].name, "parent");
}

// pnpm 11 keeps peers of auto-installed peers contextual to the
// virtual store. If direct dep `consumer` peers on `plugin`, and the
// auto-installed `plugin` peers on `host`, only `plugin` becomes an
// importer dep; `host` is wired later by `apply_peer_contexts`.
#[test]
fn hoist_auto_installed_peers_does_not_hoist_auto_peer_peers_to_importer() {
    let consumer = mk_locked(
        "consumer",
        "1.0.0",
        &[("plugin", "2.0.0")],
        &[("plugin", "^2")],
    );
    let plugin = mk_locked("plugin", "2.0.0", &[("host", "3.0.0")], &[("host", "^3")]);
    let host = mk_locked("host", "3.0.0", &[], &[]);

    let mut packages = BTreeMap::new();
    packages.insert("consumer@1.0.0".to_string(), consumer);
    packages.insert("plugin@2.0.0".to_string(), plugin);
    packages.insert("host@3.0.0".to_string(), host);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "consumer".to_string(),
            dep_path: "consumer@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let hoisted = hoist_auto_installed_peers(graph);
    let root = hoisted.importers.get(".").unwrap();

    assert_eq!(root.len(), 2);
    assert_eq!(root[0].name, "consumer");
    assert_eq!(root[1].name, "plugin");
    assert_eq!(root[1].dep_path, "plugin@2.0.0");
}

// pnpm's `auto-install-peers` only fills in *required* peers — an
// optional peer (`peerDependenciesMeta.optional = true`) is never
// promoted to the importer, even when another dependency already
// pulled a matching version into the graph. Without the skip, the
// hoist pass would surface `node-sass` as an importer direct dep
// (lockfile importers entry + top-level node_modules symlink) where
// pnpm has none. The required peer alongside proves the skip is
// targeted.
#[test]
fn hoist_auto_installed_peers_skips_optional_peers() {
    let mut loader = mk_locked(
        "loader",
        "1.0.0",
        &[("webpack", "5.0.0")],
        &[("webpack", "^5"), ("node-sass", "^9")],
    );
    loader.peer_dependencies_meta.insert(
        "node-sass".to_string(),
        aube_lockfile::PeerDepMeta { optional: true },
    );
    // `node-sass` is in the graph anyway — a second direct dep
    // depends on it as a regular dependency.
    let legacy = mk_locked("legacy", "1.0.0", &[("node-sass", "9.0.0")], &[]);
    let node_sass = mk_locked("node-sass", "9.0.0", &[], &[]);
    let webpack = mk_locked("webpack", "5.0.0", &[], &[]);

    let mut packages = BTreeMap::new();
    packages.insert("loader@1.0.0".to_string(), loader);
    packages.insert("legacy@1.0.0".to_string(), legacy);
    packages.insert("node-sass@9.0.0".to_string(), node_sass);
    packages.insert("webpack@5.0.0".to_string(), webpack);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![
            DirectDep {
                name: "loader".to_string(),
                dep_path: "loader@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("^1".to_string()),
            },
            DirectDep {
                name: "legacy".to_string(),
                dep_path: "legacy@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("^1".to_string()),
            },
        ],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let hoisted = hoist_auto_installed_peers(graph);
    let root = hoisted.importers.get(".").unwrap();

    // The required peer `webpack` hoists; the optional peer
    // `node-sass` does not, despite being resolved in the graph.
    assert_eq!(root.len(), 3);
    assert!(root.iter().any(|d| d.name == "webpack"));
    assert!(
        root.iter().all(|d| d.name != "node-sass"),
        "optional peer must not be hoisted to the importer"
    );
}

// If the peer is already in the importer's direct deps, hoist is a
// no-op — we don't duplicate or shadow the user's own specifier.
#[test]
fn hoist_auto_installed_peers_leaves_already_satisfied_peers_alone() {
    let consumer = mk_locked(
        "consumer",
        "1.0.0",
        &[("react", "17.0.2")],
        &[("react", "^17 || ^18")],
    );
    let react = mk_locked("react", "17.0.2", &[], &[]);

    let mut packages = BTreeMap::new();
    packages.insert("consumer@1.0.0".to_string(), consumer);
    packages.insert("react@17.0.2".to_string(), react);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![
            DirectDep {
                name: "consumer".to_string(),
                dep_path: "consumer@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("^1".to_string()),
            },
            DirectDep {
                name: "react".to_string(),
                dep_path: "react@17.0.2".to_string(),
                dep_type: DepType::Production,
                specifier: Some("17.0.2".to_string()),
            },
        ],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let hoisted = hoist_auto_installed_peers(graph);
    let root = hoisted.importers.get(".").unwrap();

    // Still just the two original entries — no extra react snuck in.
    assert_eq!(root.len(), 2);
    let react_dep = root.iter().find(|d| d.name == "react").unwrap();
    // The user's own pin (17.0.2) survives — not clobbered by the
    // peer range.
    assert_eq!(react_dep.specifier.as_deref(), Some("17.0.2"));
}

// `detect_unmet_peers` should flag a package whose declared peer
// range isn't satisfied by whatever the graph ends up providing.
// This is the core case: user pins `react@15.7.0`, a consumer
// declares `peer react: ^18`, and we need a warning so the user
// knows their runtime will break.
#[test]
fn detect_unmet_peers_flags_version_mismatch() {
    let mut consumer = mk_locked(
        "consumer",
        "1.0.0",
        &[("react", "15.7.0")],
        &[("react", "^18")],
    );
    consumer.dep_path = "consumer@1.0.0(react@15.7.0)".to_string();

    let mut packages = BTreeMap::new();
    packages.insert(consumer.dep_path.clone(), consumer);

    let graph = LockfileGraph {
        importers: BTreeMap::new(),
        packages,
        ..Default::default()
    };

    let unmet = detect_unmet_peers(&graph);
    assert_eq!(unmet.len(), 1, "expected one unmet peer, got {unmet:?}");
    let u = &unmet[0];
    assert_eq!(u.from_name, "consumer");
    assert_eq!(u.peer_name, "react");
    assert_eq!(u.declared, "^18");
    assert_eq!(u.found.as_deref(), Some("15.7.0"));
}

// A prerelease provider satisfies a range its base release satisfies.
#[test]
fn detect_unmet_peers_accepts_prerelease_of_in_range_base() {
    let mut consumer = mk_locked(
        "consumer",
        "1.0.0",
        &[("react", "19.0.0-rc.1")],
        &[("react", "^18 || ^19")],
    );
    consumer.dep_path = "consumer@1.0.0(react@19.0.0-rc.1)".to_string();
    let mut packages = BTreeMap::new();
    packages.insert(consumer.dep_path.clone(), consumer);
    let graph = LockfileGraph {
        packages,
        ..Default::default()
    };
    assert!(detect_unmet_peers(&graph).is_empty());
}

// When the resolved version *does* satisfy the declared range, no
// warning should fire.
#[test]
fn detect_unmet_peers_silent_when_satisfied() {
    let mut consumer = mk_locked(
        "consumer",
        "1.0.0",
        &[("react", "18.2.0")],
        &[("react", "^17 || ^18")],
    );
    consumer.dep_path = "consumer@1.0.0(react@18.2.0)".to_string();

    let mut packages = BTreeMap::new();
    packages.insert(consumer.dep_path.clone(), consumer);

    let graph = LockfileGraph {
        importers: BTreeMap::new(),
        packages,
        ..Default::default()
    };
    assert!(detect_unmet_peers(&graph).is_empty());
}

// Peer declared but completely absent from `pkg.dependencies` —
// exercises the `found: None` branch that drives the "missing
// required peer" display path in `check_unmet_peers`. Rare in
// practice because the BFS peer walk usually drags *some* version
// in, but possible for corner cases (registry fetch failure, etc).
#[test]
fn detect_unmet_peers_flags_completely_missing_peer() {
    let mut consumer = mk_locked("consumer", "1.0.0", &[], &[("react", "^18")]);
    consumer.dep_path = "consumer@1.0.0".to_string();

    let mut packages = BTreeMap::new();
    packages.insert(consumer.dep_path.clone(), consumer);

    let graph = LockfileGraph {
        importers: BTreeMap::new(),
        packages,
        ..Default::default()
    };

    let unmet = detect_unmet_peers(&graph);
    assert_eq!(unmet.len(), 1);
    let u = &unmet[0];
    assert_eq!(u.from_name, "consumer");
    assert_eq!(u.peer_name, "react");
    assert_eq!(u.declared, "^18");
    assert_eq!(u.found, None);
}

// Optional peers are suppressed even when they would otherwise be
// flagged — matches pnpm's `peerDependenciesMeta.optional` behavior
// with `auto-install-peers=true`.
#[test]
fn detect_unmet_peers_skips_optional_peers() {
    let mut consumer = mk_locked(
        "consumer",
        "1.0.0",
        &[("react", "15.7.0")],
        &[("react", "^18")],
    );
    consumer.dep_path = "consumer@1.0.0(react@15.7.0)".to_string();
    consumer.peer_dependencies_meta.insert(
        "react".to_string(),
        aube_lockfile::PeerDepMeta { optional: true },
    );

    let mut packages = BTreeMap::new();
    packages.insert(consumer.dep_path.clone(), consumer);

    let graph = LockfileGraph {
        importers: BTreeMap::new(),
        packages,
        ..Default::default()
    };
    assert!(detect_unmet_peers(&graph).is_empty());
}

// Mutual dependency cycles must not hang the BFS resolver. The
// walker dedupes on `name@version`, so the second time the cycle
// brings us back to a package we already resolved, we wire the
// parent edge but skip recursing into its transitives.
//
//     cycle-a@1.0.0 -> cycle-b@1.0.0
//     cycle-b@1.0.0 -> cycle-a@1.0.0
#[tokio::test]
async fn resolve_terminates_on_dependency_cycle() {
    let mut a = make_packument("cycle-a", &["1.0.0"], "1.0.0");
    a.versions
        .get_mut("1.0.0")
        .unwrap()
        .dependencies
        .insert("cycle-b".to_string(), "1.0.0".to_string());
    let mut b = make_packument("cycle-b", &["1.0.0"], "1.0.0");
    b.versions
        .get_mut("1.0.0")
        .unwrap()
        .dependencies
        .insert("cycle-a".to_string(), "1.0.0".to_string());

    // The RegistryClient is never hit because we pre-seed the cache.
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver.cache.insert("cycle-a".to_string(), a.into());
    resolver.cache.insert("cycle-b".to_string(), b.into());

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("cycle-a".to_string(), "1.0.0".to_string());

    let graph = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        resolver.resolve(&manifest, None),
    )
    .await
    .expect("resolver hung on dependency cycle")
    .expect("resolve failed");

    assert!(graph.packages.contains_key("cycle-a@1.0.0"));
    assert!(graph.packages.contains_key("cycle-b@1.0.0"));
    assert_eq!(
        graph.packages["cycle-a@1.0.0"].dependencies.get("cycle-b"),
        Some(&"1.0.0".to_string())
    );
    assert_eq!(
        graph.packages["cycle-b@1.0.0"].dependencies.get("cycle-a"),
        Some(&"1.0.0".to_string())
    );
}

// pnpm v11.5.0 fixed a dep-path calculation hang for an npm alias
// participating in a peer cycle. Keep the fixture small but preserve
// the shape: root installs `alias-a -> npm:real-a`, `real-a` peers on
// `b`, and `b` peers back on the alias name while depending on the
// same alias.
#[tokio::test]
async fn resolve_terminates_on_npm_alias_peer_cycle() {
    let mut real_a = make_packument("real-a", &["1.0.0"], "1.0.0");
    let real_a_meta = real_a.versions.get_mut("1.0.0").unwrap();
    real_a_meta
        .dependencies
        .insert("b".to_string(), "1.0.0".to_string());
    real_a_meta
        .peer_dependencies
        .insert("b".to_string(), "^1.0.0".to_string());

    let mut b = make_packument("b", &["1.0.0"], "1.0.0");
    let b_meta = b.versions.get_mut("1.0.0").unwrap();
    b_meta
        .dependencies
        .insert("alias-a".to_string(), "npm:real-a@1.0.0".to_string());
    b_meta
        .peer_dependencies
        .insert("alias-a".to_string(), "1.0.0".to_string());

    // The RegistryClient is never hit because we pre-seed the cache.
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver.cache.insert("real-a".to_string(), real_a.into());
    resolver.cache.insert("b".to_string(), b.into());

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("alias-a".to_string(), "npm:real-a@1.0.0".to_string());
    manifest
        .dependencies
        .insert("b".to_string(), "1.0.0".to_string());

    let graph = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        resolver.resolve(&manifest, None),
    )
    .await
    .expect("resolver hung on npm-alias peer cycle")
    .expect("resolve failed");

    let alias_dep_path = graph
        .importers
        .get(".")
        .and_then(|deps| deps.iter().find(|dep| dep.name == "alias-a"))
        .map(|dep| dep.dep_path.as_str())
        .expect("root alias dependency should be present");
    let alias_pkg = graph
        .packages
        .get(alias_dep_path)
        .expect("alias package should be keyed by the alias dep_path");
    assert_eq!(alias_pkg.name, "alias-a");
    assert_eq!(alias_pkg.version, "1.0.0");
    assert_eq!(alias_pkg.alias_of.as_deref(), Some("real-a"));
    assert_eq!(alias_pkg.registry_name(), "real-a");
    assert!(
        graph
            .packages
            .keys()
            .all(|dep_path| !dep_path.starts_with("real-a@")),
        "alias package should not leak a real-name dep_path"
    );
    assert!(
        graph.packages.values().any(|pkg| pkg.name == "b"),
        "peer package should resolve"
    );
}

#[tokio::test]
async fn auto_install_peers_installs_missing_required_peer() {
    let mut consumer = make_packument("consumer", &["1.0.0"], "1.0.0");
    consumer
        .versions
        .get_mut("1.0.0")
        .unwrap()
        .peer_dependencies
        .insert("react".to_string(), "^18".to_string());
    let react = make_packument("react", &["18.2.0"], "18.2.0");

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver
        .cache
        .insert("consumer".to_string(), consumer.into());
    resolver.cache.insert("react".to_string(), react.into());

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("consumer".to_string(), "1.0.0".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("resolve failed");

    assert!(graph_has_package(&graph, "consumer", "1.0.0"));
    assert!(
        graph_has_package(&graph, "react", "18.2.0"),
        "missing required peer should be auto-installed"
    );
    let importer = graph.importers.get(".").unwrap();
    assert_eq!(
        importer
            .iter()
            .map(|dep| dep.name.as_str())
            .collect::<Vec<_>>(),
        vec!["consumer"],
        "a dependency's peer stays in its peer context instead of becoming an importer dependency"
    );
}

#[tokio::test]
async fn auto_install_peers_installs_importers_own_required_peer() {
    let react = make_packument("react", &["19.2.0"], "19.2.0");

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver.cache.insert("react".to_string(), react.into());

    let mut manifest = PackageJson::default();
    manifest
        .peer_dependencies
        .insert("react".to_string(), "19.2.0".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("resolve failed");

    let importer = graph.importers.get(".").unwrap();
    assert_eq!(importer.len(), 1);
    assert_eq!(importer[0].name, "react");
    assert_eq!(importer[0].specifier.as_deref(), Some("19.2.0"));
    assert_eq!(importer[0].dep_type, DepType::Production);
    assert!(graph_has_package(&graph, "react", "19.2.0"));
}

#[tokio::test]
async fn auto_install_peers_skips_importers_own_optional_peer() {
    let react = make_packument("react", &["19.2.0"], "19.2.0");

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver.cache.insert("react".to_string(), react.into());

    let mut manifest = PackageJson::default();
    manifest
        .peer_dependencies
        .insert("react".to_string(), "19.2.0".to_string());
    manifest.extra.insert(
        "peerDependenciesMeta".to_string(),
        serde_json::json!({"react": {"optional": true}}),
    );

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("resolve failed");

    assert!(graph.importers.get(".").unwrap().is_empty());
    assert!(!graph_has_package(&graph, "react", "19.2.0"));
}

#[tokio::test]
async fn auto_install_peers_uses_importer_declared_peer_name_without_extra_version() {
    let mut plugin = make_packument("plugin", &["1.0.0"], "1.0.0");
    plugin
        .versions
        .get_mut("1.0.0")
        .unwrap()
        .peer_dependencies
        .insert("eslint".to_string(), "^8.56.0".to_string());
    let eslint = make_packument("eslint", &["8.57.1", "9.0.0"], "9.0.0");

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver.cache.insert("plugin".to_string(), plugin.into());
    resolver.cache.insert("eslint".to_string(), eslint.into());

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("eslint".to_string(), "^9".to_string());
    manifest
        .dependencies
        .insert("plugin".to_string(), "1.0.0".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("resolve failed");

    assert!(graph_has_package(&graph, "eslint", "9.0.0"));
    assert!(graph_has_package(&graph, "plugin", "1.0.0"));
    assert!(
        !graph_has_package(&graph, "eslint", "8.57.1"),
        "importer-declared peer name should not pull a second compatible peer tree"
    );
    let unmet = detect_unmet_peers(&graph);
    assert!(
        unmet.iter().any(|unmet| unmet.from_name == "plugin"
            && unmet.peer_name == "eslint"
            && unmet.declared == "^8.56.0"
            && unmet.found.as_deref() == Some("9.0.0")),
        "incompatible importer peer should surface as a version-mismatch warning"
    );
}

#[tokio::test]
async fn auto_install_peers_skips_unrequested_optional_peer_alternatives() {
    let mut loader = make_packument("loader", &["1.0.0"], "1.0.0");
    let loader_meta = loader.versions.get_mut("1.0.0").unwrap();
    loader_meta
        .peer_dependencies
        .insert("sass".to_string(), "^1".to_string());
    loader_meta
        .peer_dependencies
        .insert("webpack".to_string(), "^5".to_string());
    loader_meta
        .peer_dependencies
        .insert("@rspack/core".to_string(), "^1".to_string());
    loader_meta
        .peer_dependencies
        .insert("node-sass".to_string(), "^9".to_string());
    loader_meta.peer_dependencies_meta.insert(
        "@rspack/core".to_string(),
        aube_registry::PeerDepMeta { optional: true },
    );
    loader_meta.peer_dependencies_meta.insert(
        "node-sass".to_string(),
        aube_registry::PeerDepMeta { optional: true },
    );

    let sass = make_packument("sass", &["1.69.0"], "1.69.0");
    let webpack = make_packument("webpack", &["5.0.0"], "5.0.0");
    let rspack = make_packument("@rspack/core", &["1.0.0"], "1.0.0");
    let node_sass = make_packument("node-sass", &["9.0.0"], "9.0.0");

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver.cache.insert("loader".to_string(), loader.into());
    resolver.cache.insert("sass".to_string(), sass.into());
    resolver.cache.insert("webpack".to_string(), webpack.into());
    resolver
        .cache
        .insert("@rspack/core".to_string(), rspack.into());
    resolver
        .cache
        .insert("node-sass".to_string(), node_sass.into());

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("loader".to_string(), "1.0.0".to_string());
    manifest
        .dependencies
        .insert("sass".to_string(), "^1".to_string());
    manifest
        .dependencies
        .insert("webpack".to_string(), "^5".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("resolve failed");

    assert!(graph_has_package(&graph, "loader", "1.0.0"));
    assert!(graph_has_package(&graph, "sass", "1.69.0"));
    assert!(graph_has_package(&graph, "webpack", "5.0.0"));
    assert!(
        !graph_has_package(&graph, "@rspack/core", "1.0.0"),
        "optional peer alternative should not be auto-installed"
    );
    assert!(
        !graph_has_package(&graph, "node-sass", "9.0.0"),
        "optional peer alternative should not be auto-installed"
    );
}

// Scenario test for the bug Cursor Bugbot flagged on #142:
// lockfile has `dep-a@1.0.0`; manifest wants both `dep-a@^1`
// (matches lockfile) AND `other-a@^2` (fresh); `other-a@2.0.0`
// declares a transitive `dep-a@^2` that no lockfile entry
// satisfies.
//
// Correct behavior: resolver picks dep-a@1.0.0 for the direct
// dep (via lockfile reuse) and dep-a@2.0.0 for the transitive
// (via the fetch path).
//
// The original bug: `ensure_fetch!` wrongly skipped the spawn
// when `resolved_versions[dep-a]` was non-empty, regardless of
// whether the packument was actually in `self.cache`. The
// lockfile-reuse path populates `resolved_versions` without
// ever caching the packument, so the transitive dep-a@^2 task
// fell through to the fetch-wait loop, called `ensure_fetch!`,
// got skipped, and panicked with "packument fetch disappeared
// before completing". The fix removes the `resolved_versions`
// guard from `ensure_fetch!` — the macro now checks only
// in-flight + cache, and prefetch gating on lockfile-covered
// names is done by callers via an explicit `existing_names`
// check.
//
// Note: this test pre-seeds the resolver cache with both
// packuments, so the wait-for-fetch loop exits immediately
// without actually calling `ensure_fetch!` — which means the
// test passes with or without the fix. It's kept as an
// end-to-end scenario assertion (resolver produces the
// expected two-version graph) rather than a direct regression
// test for the `ensure_fetch!` bug itself. Triggering the
// actual bug requires a real registry mock that returns the
// packument during the wait loop, which the unit-test harness
// doesn't have; the BATS suite covers the end-to-end path
// through a local Verdaccio registry.
#[tokio::test]
async fn resolve_handles_lockfile_reused_name_with_incompatible_transitive_range() {
    // Packument for `dep-a` has both a 1.x and a 2.x line; only
    // 1.0.0 is in the (fake) lockfile, so the fetch path has to
    // cover the 2.x case.
    let dep_a = make_packument("dep-a", &["1.0.0", "2.0.0"], "2.0.0");
    // `other-a@2.0.0` is the package that triggers the
    // transitive `dep-a@^2` task.
    let mut other_a = make_packument("other-a", &["2.0.0"], "2.0.0");
    other_a
        .versions
        .get_mut("2.0.0")
        .unwrap()
        .dependencies
        .insert("dep-a".to_string(), "^2".to_string());

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    // Pre-seed the in-memory packument cache so the resolver
    // never needs to touch the fake registry URL.
    resolver.cache.insert("dep-a".to_string(), dep_a.into());
    resolver.cache.insert("other-a".to_string(), other_a.into());

    // Existing lockfile: has `dep-a@1.0.0` (the lockfile-reuse
    // hit) but nothing else. `other-a@^2` is a fresh dep that
    // won't lockfile-reuse.
    let mut existing_pkgs: BTreeMap<String, LockedPackage> = BTreeMap::new();
    existing_pkgs.insert(
        "dep-a@1.0.0".to_string(),
        LockedPackage {
            name: "dep-a".to_string(),
            version: "1.0.0".to_string(),
            dep_path: "dep-a@1.0.0".to_string(),
            ..Default::default()
        },
    );
    let existing = LockfileGraph {
        packages: existing_pkgs,
        importers: BTreeMap::new(),
        settings: Default::default(),
        overrides: BTreeMap::new(),
        package_extensions_checksum: None,
        pnpmfile_checksum: None,
        ignored_optional_dependencies: BTreeSet::new(),
        times: BTreeMap::new(),
        skipped_optional_dependencies: BTreeMap::new(),
        catalogs: BTreeMap::new(),
        bun_config_version: None,
        patched_dependencies: BTreeMap::new(),
        trusted_dependencies: Vec::new(),
        runtimes: BTreeMap::new(),
        extra_fields: BTreeMap::new(),
        workspace_extra_fields: BTreeMap::new(),
    };

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("dep-a".to_string(), "^1".to_string());
    manifest
        .dependencies
        .insert("other-a".to_string(), "^2".to_string());

    let graph = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        resolver.resolve(&manifest, Some(&existing)),
    )
    .await
    .expect("resolver hung")
    .expect("resolve failed");

    // Both versions of dep-a should be in the resolved graph:
    // 1.0.0 from lockfile-reuse, 2.0.0 from the fetch path.
    assert!(
        graph.packages.contains_key("dep-a@1.0.0"),
        "dep-a@1.0.0 missing (lockfile reuse)"
    );
    assert!(
        graph.packages.contains_key("dep-a@2.0.0"),
        "dep-a@2.0.0 missing (transitive fetch fell through the ensure_fetch guard)"
    );
    assert!(graph.packages.contains_key("other-a@2.0.0"));
}

#[tokio::test]
async fn lockfile_reuse_preserves_transitive_optional_edges() {
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);

    let mut existing_pkgs: BTreeMap<String, LockedPackage> = BTreeMap::new();
    existing_pkgs.insert(
        "host@1.0.0".to_string(),
        LockedPackage {
            name: "host".to_string(),
            version: "1.0.0".to_string(),
            dep_path: "host@1.0.0".to_string(),
            dependencies: [("native".to_string(), "1.0.0".to_string())].into(),
            optional_dependencies: [("native".to_string(), "1.0.0".to_string())].into(),
            ..Default::default()
        },
    );
    existing_pkgs.insert(
        "native@1.0.0".to_string(),
        LockedPackage {
            name: "native".to_string(),
            version: "1.0.0".to_string(),
            dep_path: "native@1.0.0".to_string(),
            ..Default::default()
        },
    );
    let existing = LockfileGraph {
        packages: existing_pkgs,
        importers: BTreeMap::new(),
        settings: Default::default(),
        overrides: BTreeMap::new(),
        package_extensions_checksum: None,
        pnpmfile_checksum: None,
        ignored_optional_dependencies: BTreeSet::new(),
        times: BTreeMap::new(),
        skipped_optional_dependencies: BTreeMap::new(),
        catalogs: BTreeMap::new(),
        bun_config_version: None,
        patched_dependencies: BTreeMap::new(),
        trusted_dependencies: Vec::new(),
        runtimes: BTreeMap::new(),
        extra_fields: BTreeMap::new(),
        workspace_extra_fields: BTreeMap::new(),
    };

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("host".to_string(), "1.0.0".to_string());

    let graph = resolver
        .resolve(&manifest, Some(&existing))
        .await
        .expect("resolve failed");

    let host = graph.packages.get("host@1.0.0").unwrap();
    assert_eq!(host.dependencies.get("native").unwrap(), "1.0.0");
    assert_eq!(
        host.optional_dependencies.get("native").unwrap(),
        "1.0.0",
        "lockfile reuse must keep the optional edge metadata for write()"
    );
}

#[tokio::test]
async fn lockfile_reuse_recomputes_optional_peer_edges() {
    // pnpm/aube snapshots include peer edges but do not say whether the
    // same name was also declared in dependencies or optionalDependencies.
    for format in ["memory", "pnpm", "npm", "pnpm-npm"] {
        for provider in [
            "removed",
            "stale",
            "direct",
            "transitive",
            "dependency",
            "optional",
        ] {
            let client = Arc::new(aube_registry::client::RegistryClient::new(
                "http://127.0.0.1:0",
            ));
            let mut resolver = Resolver::new(client);
            let mut host = make_packument("host", &["1.0.0"], "1.0.0");
            let meta = host.versions.get_mut("1.0.0").unwrap();
            meta.peer_dependencies.insert("peer".into(), "^1".into());
            meta.peer_dependencies
                .insert("required".into(), "^1".into());
            meta.peer_dependencies_meta
                .insert("peer".into(), aube_registry::PeerDepMeta { optional: true });
            if provider == "dependency" {
                meta.dependencies.insert("peer".into(), "^1".into());
            } else if provider == "optional" {
                meta.optional_dependencies
                    .insert("peer".into(), "^1".into());
            }
            let mut peer = make_packument("peer", &["1.0.0"], "1.0.0");
            peer.versions
                .get_mut("1.0.0")
                .unwrap()
                .dependencies
                .insert("child".into(), "^1".into());
            let mut holder = make_packument("holder", &["1.0.0"], "1.0.0");
            holder
                .versions
                .get_mut("1.0.0")
                .unwrap()
                .dependencies
                .insert("peer".into(), "^1".into());
            for packument in [
                host.clone(),
                peer,
                holder,
                make_packument("child", &["1.0.0"], "1.0.0"),
                make_packument("required", &["1.0.0"], "1.0.0"),
            ] {
                resolver
                    .cache
                    .insert(packument.name.clone(), packument.into());
            }
            let mut manifest = PackageJson::default();
            manifest.dependencies.insert("host".into(), "^1".into());
            manifest.dependencies.insert("peer".into(), "^1".into());
            if provider == "transitive" {
                manifest.dependencies.insert("holder".into(), "^1".into());
            }
            let initial = resolver.resolve(&manifest, None).await.unwrap();
            assert!(graph_has_package(&initial, "peer", "1.0.0"));

            let dir = tempfile::tempdir().unwrap();
            let mut existing = match format {
                "pnpm" => {
                    let path = dir.path().join("pnpm-lock.yaml");
                    aube_lockfile::pnpm::write(&path, &initial, &manifest).unwrap();
                    aube_lockfile::pnpm::parse(&path).unwrap()
                }
                "npm" => {
                    let path = dir.path().join("package-lock.json");
                    aube_lockfile::npm::write(&path, &initial, &manifest).unwrap();
                    aube_lockfile::npm::parse(&path).unwrap()
                }
                "pnpm-npm" => {
                    let pnpm = dir.path().join("pnpm-lock.yaml");
                    aube_lockfile::pnpm::write(&pnpm, &initial, &manifest).unwrap();
                    let converted = aube_lockfile::pnpm::parse(&pnpm).unwrap();
                    let npm = dir.path().join("package-lock.json");
                    aube_lockfile::npm::write(&npm, &converted, &manifest).unwrap();
                    aube_lockfile::npm::parse(&npm).unwrap()
                }
                _ => initial,
            };
            if provider != "direct" {
                manifest.dependencies.remove("peer");
            }
            if provider == "stale" {
                existing
                    .importers
                    .get_mut(".")
                    .unwrap()
                    .retain(|dep| dep.name != "peer");
            }
            // Metadata hydration must still prefer the locked host version.
            let mut newer = host.versions["1.0.0"].clone();
            newer.version = "1.1.0".into();
            host.versions.insert("1.1.0".into(), newer);
            host.dist_tags.insert("latest".into(), "1.1.0".into());
            resolver.cache.insert("host".into(), host.into());
            let graph = resolver.resolve(&manifest, Some(&existing)).await.unwrap();
            let kept = !matches!(provider, "removed" | "stale");
            for name in ["peer", "child"] {
                assert_eq!(
                    graph_has_package(&graph, name, "1.0.0"),
                    kept,
                    "{format}: {provider}: unexpected retention of {name}"
                );
            }
            assert!(graph_has_package(&graph, "host", "1.0.0"));
            assert!(!graph_has_package(&graph, "host", "1.1.0"));
            assert!(graph_has_package(&graph, "required", "1.0.0"));
            let host = graph.packages.values().find(|p| p.name == "host").unwrap();
            assert_eq!(host.dependencies.contains_key("peer"), kept);
            assert_eq!(host.dep_path.contains("(peer@"), kept);
            if matches!(provider, "dependency" | "optional") {
                assert_eq!(
                    host.optional_dependencies.contains_key("peer"),
                    provider == "optional",
                    "{format}: {provider}"
                );
            }
        }
    }
}

#[tokio::test]
async fn lockfile_reuse_preserves_existing_optional_only_peers() {
    for dedupe in [false, true] {
        for auto_install in [false, true] {
            for source in ["online", "offline"] {
                for provider in [
                    "optional-only",
                    "independent",
                    "new-direct-in-range",
                    "new-direct-out-of-range",
                    "independent-new-direct",
                    "new-ancestor-in-range",
                    "new-ancestor-out-of-range",
                    "workspace-other-in-range",
                    "workspace-other-out-of-range",
                    "workspace-root-on-in-range",
                    "workspace-root-on-out-of-range",
                    "workspace-root-off-in-range",
                    "workspace-root-off-out-of-range",
                    "removed-consumer",
                    // Intentional aube pruning from #1920 unused-optional-peers;
                    // pnpm keeps the provider after these removals.
                    "removed-direct",
                    "removed-transitive",
                    // Host-filter contract, independent of pnpm parity.
                    "filtered",
                    "removed-filtered-ancestor",
                    "removed-ignored-ancestor",
                    "removed-vulnerable-ancestor",
                ] {
                    let dir = tempfile::tempdir().unwrap();
                    let path = dir.path().join("pnpm-lock.yaml");
                    // pnpm keeps this optional-only binding after removing the
                    // original direct provider, including its optional subtree.
                    std::fs::write(
                        &path,
                        r#"
lockfileVersion: '9.0'
importers:
  .:
    dependencies:
      host:
        specifier: ^1
        version: 1.0.0(peer@1.0.0)
packages:
  host@1.0.0:
    peerDependencies:
      peer: ^1
    peerDependenciesMeta:
      peer:
        optional: true
  peer@1.0.0: {}
  child@1.0.0: {}
snapshots:
  host@1.0.0(peer@1.0.0):
    optionalDependencies:
      peer: 1.0.0
  peer@1.0.0:
    dependencies:
      child: 1.0.0
    optional: true
  child@1.0.0:
    optional: true
"#,
                    )
                    .unwrap();
                    let mut existing = aube_lockfile::pnpm::parse(&path).unwrap();
                    if provider == "removed-direct" {
                        existing.importers.get_mut(".").unwrap().push(DirectDep {
                            name: "peer".into(),
                            dep_path: "peer@1.0.0".into(),
                            dep_type: DepType::Optional,
                            specifier: Some("^1".into()),
                        });
                    } else if matches!(
                        provider,
                        "removed-transitive"
                            | "independent"
                            | "independent-new-direct"
                            | "removed-filtered-ancestor"
                            | "removed-ignored-ancestor"
                            | "removed-vulnerable-ancestor"
                    ) {
                        let holder = mk_locked("holder", "1.0.0", &[("peer", "1.0.0")], &[]);
                        existing.packages.insert(holder.dep_path.clone(), holder);
                        existing.importers.get_mut(".").unwrap().push(DirectDep {
                            name: "holder".into(),
                            dep_path: "holder@1.0.0".into(),
                            dep_type: DepType::Production,
                            specifier: Some("^1".into()),
                        });
                    } else if provider == "filtered" {
                        existing.packages.get_mut("peer@1.0.0").unwrap().os =
                            vec!["unsupported-test-platform".into()].into();
                    }
                    if provider.starts_with("removed-") && provider.ends_with("-ancestor") {
                        let holder = existing.packages.get_mut("holder@1.0.0").unwrap();
                        holder.optional = true;
                        if provider == "removed-filtered-ancestor" {
                            holder.os = vec!["unsupported-test-platform".into()].into();
                        }
                        existing
                            .importers
                            .get_mut(".")
                            .unwrap()
                            .last_mut()
                            .unwrap()
                            .dep_type = DepType::Optional;
                    }
                    if provider == "independent" {
                        existing
                            .packages
                            .get_mut("host@1.0.0(peer@1.0.0)")
                            .unwrap()
                            .peer_dependencies
                            .insert("peer".into(), "^2".into());
                    }
                    let client = aube_registry::client::RegistryClient::new("http://127.0.0.1:0");
                    let client = if source == "offline" {
                        client.with_network_mode(aube_registry::NetworkMode::Offline)
                    } else {
                        client
                    };
                    let mut resolver = Resolver::new(Arc::new(client))
                        .with_auto_install_peers(auto_install)
                        .with_dedupe_peer_dependents(dedupe);
                    if provider == "removed-ignored-ancestor" {
                        resolver
                            .ignored_optional_dependencies
                            .insert("holder".into());
                    }
                    if provider == "removed-vulnerable-ancestor" {
                        resolver = resolver.with_vulnerable_ranges(BTreeMap::from([(
                            "holder".into(),
                            vec!["*".into()],
                        )]));
                    }
                    let mut host = make_packument("host", &["1.0.0"], "1.0.0");
                    let meta = host.versions.get_mut("1.0.0").unwrap();
                    let peer_range = if provider == "independent" {
                        "^2"
                    } else {
                        "^1"
                    };
                    meta.peer_dependencies
                        .insert("peer".into(), peer_range.into());
                    meta.peer_dependencies_meta
                        .insert("peer".into(), aube_registry::PeerDepMeta { optional: true });
                    // Keep declarations for removal/filtering; the unchanged
                    // offline case must also work without cached packuments.
                    if source == "online" || provider != "optional-only" {
                        resolver.cache.insert("host".into(), host.into());
                    }
                    resolver.cache.insert(
                        "unrelated".into(),
                        make_packument("unrelated", &["1.0.0"], "1.0.0").into(),
                    );
                    let mut manifest = PackageJson::default();
                    manifest.dependencies.insert("host".into(), "^1".into());
                    manifest
                        .dependencies
                        .insert("unrelated".into(), "1.0.0".into());
                    if matches!(provider, "independent" | "independent-new-direct") {
                        manifest.dependencies.insert("holder".into(), "^1".into());
                    }
                    let replacement = if provider.ends_with("in-range") {
                        "1.1.0"
                    } else {
                        "2.0.0"
                    };
                    let new_direct =
                        provider.starts_with("new-direct") || provider == "independent-new-direct";
                    let new_ancestor = provider.starts_with("new-ancestor");
                    if new_direct || new_ancestor {
                        resolver.cache.insert(
                            "peer".into(),
                            make_packument("peer", &[replacement], replacement).into(),
                        );
                        if new_direct {
                            manifest
                                .dependencies
                                .insert("peer".into(), replacement.into());
                        } else {
                            manifest.dependencies.remove("host");
                            manifest
                                .dependencies
                                .insert("ancestor".into(), "1.0.0".into());
                            let mut ancestor = make_packument("ancestor", &["1.0.0"], "1.0.0");
                            let deps =
                                &mut ancestor.versions.get_mut("1.0.0").unwrap().dependencies;
                            deps.insert("host".into(), "^1".into());
                            deps.insert("peer".into(), replacement.into());
                            resolver.cache.insert("ancestor".into(), ancestor.into());
                        }
                    }
                    if provider == "removed-consumer" {
                        manifest.dependencies.remove("host");
                    }
                    let elsewhere = provider.starts_with("workspace-");
                    let graph = if elsewhere {
                        let old_deps = existing.importers.remove(".").unwrap();
                        existing.importers.insert("member".into(), old_deps);
                        resolver.cache.insert(
                            "peer".into(),
                            make_packument("peer", &[replacement], replacement).into(),
                        );
                        resolver.resolve_peers_from_workspace_root =
                            !provider.starts_with("workspace-root-off");
                        let mut supplying = PackageJson::default();
                        supplying
                            .dependencies
                            .insert("peer".into(), replacement.into());
                        let mut manifests = vec![("member".into(), manifest)];
                        if provider.starts_with("workspace-other") {
                            manifests.push(("other".into(), supplying));
                            manifests.push((".".into(), PackageJson::default()));
                        } else {
                            manifests.push((".".into(), supplying));
                        }
                        resolver
                            .resolve_workspace(
                                &manifests,
                                Some(&existing),
                                &std::collections::HashMap::new(),
                            )
                            .await
                            .unwrap()
                    } else {
                        resolver.resolve(&manifest, Some(&existing)).await.unwrap()
                    };
                    if provider == "removed-consumer" {
                        for name in ["host", "peer", "child"] {
                            assert!(!graph_has_package(&graph, name, "1.0.0"));
                        }
                        continue;
                    }
                    let kept = matches!(provider, "optional-only" | "independent")
                        || elsewhere && replacement == "2.0.0";
                    let old_provider_survives = kept || provider == "independent-new-direct";
                    let host = graph
                        .packages
                        .values()
                        .find(|pkg| pkg.name == "host")
                        .unwrap();
                    assert_eq!(
                        host.dep_path.contains("(peer@1.0.0)"),
                        kept,
                        "{provider}, {source}, dedupe={dedupe}, auto={auto_install}"
                    );
                    assert_eq!(
                        host.optional_dependencies.contains_key("peer"),
                        kept || new_direct || new_ancestor || elsewhere
                    );
                    if new_direct || new_ancestor || elsewhere && !kept {
                        assert_eq!(
                            host.dependencies.get("peer").map(String::as_str),
                            Some(replacement),
                            "{provider}"
                        );
                        assert!(
                            host.dep_path.contains(&format!("(peer@{replacement})")),
                            "{provider}"
                        );
                    }
                    assert_eq!(
                        graph_has_package(&graph, "peer", "1.0.0"),
                        old_provider_survives
                    );
                    assert_eq!(
                        graph_has_package(&graph, "child", "1.0.0"),
                        old_provider_survives
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn lockfile_reuse_keeps_optional_peer_provided_by_preserved_importer() {
    for source in ["online", "offline"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pnpm-lock.yaml");
        std::fs::write(
            &path,
            r#"
lockfileVersion: '9.0'
importers:
  .:
    dependencies:
      host:
        specifier: ^1
        version: 1.0.0(peer@1.0.0)
  other:
    dependencies:
      peer:
        specifier: ^1
        version: 1.0.0
packages:
  host@1.0.0:
    peerDependencies:
      peer: ^1
    peerDependenciesMeta:
      peer:
        optional: true
  peer@1.0.0: {}
snapshots:
  host@1.0.0(peer@1.0.0):
    optionalDependencies:
      peer: 1.0.0
  peer@1.0.0: {}
"#,
        )
        .unwrap();
        let existing = aube_lockfile::pnpm::parse(&path).unwrap();
        let client = aube_registry::client::RegistryClient::new("http://127.0.0.1:0");
        let client = if source == "offline" {
            client.with_network_mode(aube_registry::NetworkMode::Offline)
        } else {
            client
        };
        let mut resolver = Resolver::new(Arc::new(client))
            .with_preserved_importers(BTreeSet::from(["other".to_string()]));
        let mut host = make_packument("host", &["1.0.0"], "1.0.0");
        let meta = host.versions.get_mut("1.0.0").unwrap();
        meta.peer_dependencies.insert("peer".into(), "^1".into());
        meta.peer_dependencies_meta
            .insert("peer".into(), aube_registry::PeerDepMeta { optional: true });
        resolver.cache.insert("host".into(), host.into());
        let mut manifest = PackageJson::default();
        manifest.dependencies.insert("host".into(), "^1".into());

        let graph = resolver.resolve(&manifest, Some(&existing)).await.unwrap();

        let host = graph
            .packages
            .values()
            .find(|pkg| pkg.name == "host")
            .unwrap();
        assert!(host.dep_path.contains("(peer@1.0.0)"), "{source}");
        assert!(graph_has_package(&graph, "peer", "1.0.0"), "{source}");
    }
}

#[tokio::test]
async fn lockfile_reuse_optional_peer_refresh_preserves_transitive_pins() {
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    let mut host = make_packument("host", &["1.0.0"], "1.0.0");
    let meta = host.versions.get_mut("1.0.0").unwrap();
    meta.dependencies.insert("child".into(), "^1".into());
    meta.peer_dependencies.insert("peer".into(), "^1".into());
    meta.peer_dependencies_meta
        .insert("peer".into(), aube_registry::PeerDepMeta { optional: true });
    let mut other = make_packument("other", &["1.0.0"], "1.0.0");
    other
        .versions
        .get_mut("1.0.0")
        .unwrap()
        .dependencies
        .insert("child".into(), "1.0.0".into());
    for packument in [
        host,
        other,
        make_packument("peer", &["1.0.0"], "1.0.0"),
        make_packument("child", &["1.0.0", "1.5.0"], "1.5.0"),
    ] {
        resolver
            .cache
            .insert(packument.name.clone(), packument.into());
    }
    let mut manifest = PackageJson::default();
    for name in ["host", "other", "peer"] {
        manifest.dependencies.insert(name.into(), "^1".into());
    }
    let initial = resolver.resolve(&manifest, None).await.unwrap();
    let host = initial
        .packages
        .values()
        .find(|p| p.name == "host")
        .unwrap();
    assert_eq!(host.dependencies["child"], "1.5.0");
    assert!(graph_has_package(&initial, "child", "1.0.0"));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    aube_lockfile::pnpm::write(&path, &initial, &manifest).unwrap();
    let existing = aube_lockfile::pnpm::parse(&path).unwrap();
    manifest.dependencies.remove("peer");
    let graph = resolver.resolve(&manifest, Some(&existing)).await.unwrap();
    let host = graph.packages.values().find(|p| p.name == "host").unwrap();
    let other = graph.packages.values().find(|p| p.name == "other").unwrap();
    assert_eq!(host.dependencies["child"], "1.5.0");
    assert_eq!(other.dependencies["child"], "1.0.0");
    assert!(!graph_has_package(&graph, "peer", "1.0.0"));
}

#[tokio::test]
async fn lockfile_reuse_optional_peer_unchanged_offline_without_packuments() {
    let client = Arc::new(
        aube_registry::client::RegistryClient::new("http://127.0.0.1:0")
            .with_network_mode(aube_registry::NetworkMode::Offline),
    );
    for (provider, override_rules) in [
        ("direct", &[][..]),
        ("transitive", &[][..]),
        ("optional-root", &[][..]),
        ("optional-transitive", &[][..]),
        ("direct", &[("peer", "1.0.0")][..]),
        ("transitive", &[("holder", "1.0.0")][..]),
        ("direct", &[("peer@^1.0.0", "1.0.0")][..]),
        ("direct", &[("peer", "npm:peer@1.0.0")][..]),
        (
            "direct",
            &[("peer@^1.0.0", "^2.0.0"), ("peer@^2.0.0", "1.0.0")][..],
        ),
        ("direct", &[("peer", "catalog:")][..]),
        ("transitive", &[("holder", "catalog:")][..]),
        ("direct", &[("peer", "catalog:pinned")][..]),
    ] {
        let overrides: BTreeMap<_, _> = override_rules
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        let mut catalogs = BTreeMap::from([(
            "default".to_string(),
            BTreeMap::from([
                ("peer".to_string(), "1.0.0".to_string()),
                ("holder".to_string(), "1.0.0".to_string()),
            ]),
        )]);
        catalogs.insert("pinned".into(), catalogs["default"].clone());
        let mut seed = Resolver::new(client.clone())
            .with_overrides(overrides.clone())
            .with_catalogs(catalogs.clone());
        let mut host = make_packument("host", &["1.0.0"], "1.0.0");
        let meta = host.versions.get_mut("1.0.0").unwrap();
        meta.peer_dependencies
            .insert("peer".into(), "^1.0.0".into());
        meta.peer_dependencies_meta
            .insert("peer".into(), aube_registry::PeerDepMeta { optional: true });
        let mut holder = make_packument("holder", &["1.0.0"], "1.0.0");
        let holder_meta = holder.versions.get_mut("1.0.0").unwrap();
        if provider == "optional-transitive" {
            holder_meta
                .optional_dependencies
                .insert("peer".into(), "^1.0.0".into());
        } else {
            holder_meta
                .dependencies
                .insert("peer".into(), "^1.0.0".into());
        }
        for packument in [host, holder, make_packument("peer", &["1.0.0"], "1.0.0")] {
            seed.cache.insert(packument.name.clone(), packument.into());
        }
        let mut manifest = PackageJson::default();
        manifest.dependencies.insert("host".into(), "^1.0.0".into());
        if provider == "optional-root" {
            manifest
                .optional_dependencies
                .insert("peer".into(), "^1.0.0".into());
        } else {
            manifest.dependencies.insert(
                if provider == "direct" {
                    "peer"
                } else {
                    "holder"
                }
                .into(),
                "^1.0.0".into(),
            );
        }
        let initial = seed
            .resolve(&manifest, None)
            .await
            .unwrap_or_else(|error| panic!("{provider}: {overrides:?}: seed: {error}"));
        let dir = tempfile::tempdir().unwrap();
        for format in ["pnpm", "npm"] {
            let path = dir.path().join(if format == "pnpm" {
                "pnpm-lock.yaml"
            } else {
                "package-lock.json"
            });
            let existing = if format == "pnpm" {
                aube_lockfile::pnpm::write(&path, &initial, &manifest).unwrap();
                aube_lockfile::pnpm::parse(&path).unwrap()
            } else {
                aube_lockfile::npm::write(&path, &initial, &manifest).unwrap();
                aube_lockfile::npm::parse(&path).unwrap()
            };
            let mut offline = Resolver::new(client.clone())
                .with_overrides(overrides.clone())
                .with_catalogs(catalogs.clone());
            assert!(offline.cache.is_empty());
            let result = offline.resolve(&manifest, Some(&existing)).await;
            if format == "npm" && !overrides.is_empty() {
                // npm lockfiles omit overrides, so they cannot prove that the
                // locked provider is still requested without metadata.
                let error = result.unwrap_err();
                assert!(
                    matches!(&error, Error::Registry(name, message)
                        if name == "host" && message.contains("offline: packument for host")),
                    "{provider}: {format}: {overrides:?}: {error}"
                );
                continue;
            }
            let graph = result
                .unwrap_or_else(|error| panic!("{provider}: {format}: {overrides:?}: {error}"));
            let host = graph.packages.values().find(|p| p.name == "host").unwrap();
            assert!(
                host.dependencies.contains_key("peer"),
                "{provider}: {format}: {overrides:?}"
            );
            assert!(graph_has_package(&graph, "peer", "1.0.0"));
            assert!(offline.cache.is_empty());

            if provider == "direct" && overrides.values().any(|spec| spec.starts_with("catalog:")) {
                // The raw override is unchanged, but a changed catalog value
                // no longer proves that the old provider is independently used.
                let mut changed_catalogs = catalogs.clone();
                for catalog in changed_catalogs.values_mut() {
                    for range in catalog.values_mut() {
                        *range = "2.0.0".into();
                    }
                }
                let mut changed = Resolver::new(client.clone())
                    .with_overrides(overrides.clone())
                    .with_catalogs(changed_catalogs);
                let error = changed
                    .resolve(&manifest, Some(&existing))
                    .await
                    .unwrap_err();
                assert!(
                    matches!(&error, Error::Registry(name, message)
                        if name == "host" && message.contains("offline: packument for host")),
                    "{provider}: {format}: changed catalogs: {error}"
                );
            }
        }
    }
}

#[tokio::test]
async fn lockfile_reuse_optional_peer_filtered_provider_does_not_hide_real_dependency() {
    for reason in ["platform", "ignored"] {
        let client = Arc::new(aube_registry::client::RegistryClient::new(
            "http://127.0.0.1:0",
        ));
        let mut resolver = Resolver::new(client);
        let mut host = make_packument("host", &["1.0.0"], "1.0.0");
        let meta = host.versions.get_mut("1.0.0").unwrap();
        meta.dependencies.insert("peer".into(), "^1".into());
        meta.peer_dependencies.insert("peer".into(), "^1".into());
        meta.peer_dependencies_meta
            .insert("peer".into(), aube_registry::PeerDepMeta { optional: true });
        for packument in [host, make_packument("peer", &["1.0.0"], "1.0.0")] {
            resolver
                .cache
                .insert(packument.name.clone(), packument.into());
        }
        let mut manifest = PackageJson::default();
        manifest.dependencies.insert("host".into(), "^1".into());
        manifest
            .optional_dependencies
            .insert("peer".into(), "^1".into());
        let initial = resolver.resolve(&manifest, None).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pnpm-lock.yaml");
        aube_lockfile::pnpm::write(&path, &initial, &manifest).unwrap();
        let mut existing = aube_lockfile::pnpm::parse(&path).unwrap();
        if reason == "platform" {
            existing
                .packages
                .values_mut()
                .find(|pkg| pkg.name == "peer")
                .unwrap()
                .os = vec!["unsupported-test-platform".into()].into();
        } else {
            resolver.ignored_optional_dependencies.insert("peer".into());
        }
        let graph = resolver.resolve(&manifest, Some(&existing)).await.unwrap();
        let host = graph
            .packages
            .values()
            .find(|pkg| pkg.name == "host")
            .unwrap();
        assert!(graph_has_package(&graph, "peer", "1.0.0"), "{reason}");
        assert_eq!(host.dependencies["peer"], "1.0.0");
        assert!(!host.optional_dependencies.contains_key("peer"));
    }
}

#[tokio::test]
async fn lockfile_reuse_optional_peer_keeps_real_edge_without_peer_dedupe() {
    assert_optional_peer_real_edge_with_independent_provider(false).await;
}

#[tokio::test]
async fn lockfile_reuse_optional_peer_keeps_real_edge_with_wider_peer_range() {
    assert_optional_peer_real_edge_with_independent_provider(true).await;
}

async fn assert_optional_peer_real_edge_with_independent_provider(dedupe: bool) {
    for optional in [false, true] {
        for format in ["pnpm", "pnpm-offline", "pnpm-npm"] {
            let client = Arc::new(
                aube_registry::client::RegistryClient::new("http://127.0.0.1:0")
                    .with_network_mode(aube_registry::NetworkMode::Offline),
            );
            let mut resolver = Resolver::new(client).with_dedupe_peer_dependents(dedupe);
            let mut host = make_packument("host", &["1.0.0"], "1.0.0");
            let meta = host.versions.get_mut("1.0.0").unwrap();
            let dependencies = if optional {
                &mut meta.optional_dependencies
            } else {
                &mut meta.dependencies
            };
            dependencies.insert("peer".into(), "^1".into());
            meta.peer_dependencies.insert("peer".into(), "*".into());
            meta.peer_dependencies_meta
                .insert("peer".into(), aube_registry::PeerDepMeta { optional: true });
            resolver.cache.insert("host".into(), host.into());
            resolver.cache.insert(
                "peer".into(),
                make_packument("peer", &["1.0.0", "2.0.0"], "2.0.0").into(),
            );
            let mut manifest = PackageJson::default();
            manifest.dependencies.insert("host".into(), "^1".into());
            for (name, range) in [("holder-old", "^1"), ("holder-new", "^2")] {
                let mut holder = make_packument(name, &["1.0.0"], "1.0.0");
                holder
                    .versions
                    .get_mut("1.0.0")
                    .unwrap()
                    .dependencies
                    .insert("peer".into(), range.into());
                resolver.cache.insert(name.into(), holder.into());
                manifest.dependencies.insert(name.into(), "^1".into());
            }
            let initial = resolver.resolve(&manifest, None).await.unwrap();
            let initial_host = initial
                .packages
                .values()
                .find(|pkg| pkg.name == "host")
                .unwrap();
            assert_eq!(initial_host.dependencies["peer"], "1.0.0");
            assert_eq!(
                initial_host.optional_dependencies.contains_key("peer"),
                optional
            );
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("pnpm-lock.yaml");
            aube_lockfile::pnpm::write(&path, &initial, &manifest).unwrap();
            let mut existing = aube_lockfile::pnpm::parse(&path).unwrap();
            if format == "pnpm-npm" {
                let path = dir.path().join("package-lock.json");
                aube_lockfile::npm::write(&path, &existing, &manifest).unwrap();
                existing = aube_lockfile::npm::parse(&path).unwrap();
            } else if format == "pnpm-offline" {
                resolver.cache.clear();
            }
            let graph = resolver.resolve(&manifest, Some(&existing)).await.unwrap();
            let host = graph
                .packages
                .values()
                .find(|pkg| pkg.name == "host")
                .unwrap();
            assert_eq!(
                host.dependencies.get("peer").map(String::as_str),
                Some("1.0.0"),
                "{format}: optional={optional}: dedupe={dedupe}"
            );
            assert_eq!(
                host.optional_dependencies.contains_key("peer"),
                optional,
                "{format}: optional={optional}: dedupe={dedupe}"
            );
            assert!(graph_has_package(&graph, "peer", "2.0.0"));
            if format == "pnpm-offline" {
                assert!(resolver.cache.is_empty());
            }
        }
    }
}

/// One locked version can bind an optional peer differently per context:
/// `dbg` under `low` sees `low`'s `color@1`, while the root's `dbg` takes the
/// graph's highest `color`. Reusing the lockfile must not hand one variant's
/// binding to every context, or an unrelated `aube add` rewrites the peer
/// suffix of every package above the root's `dbg`.
#[tokio::test]
async fn lockfile_reuse_keeps_per_context_optional_peer_bindings() {
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    let mut dbg = make_packument("dbg", &["1.0.0"], "1.0.0");
    dbg.versions
        .get_mut("1.0.0")
        .unwrap()
        .peer_dependencies_meta
        .insert(
            "color".into(),
            aube_registry::PeerDepMeta { optional: true },
        );
    resolver.cache.insert("dbg".into(), dbg.into());
    resolver.cache.insert(
        "color".into(),
        make_packument("color", &["1.0.0", "2.0.0"], "2.0.0").into(),
    );
    for (name, deps) in [
        ("low", &[("color", "^1"), ("dbg", "^1")][..]),
        ("high", &[("color", "^2")][..]),
    ] {
        let mut holder = make_packument(name, &["1.0.0"], "1.0.0");
        let meta = holder.versions.get_mut("1.0.0").unwrap();
        for (dep, range) in deps {
            meta.dependencies.insert((*dep).into(), (*range).into());
        }
        resolver.cache.insert(name.into(), holder.into());
    }
    resolver.cache.insert(
        "extra".into(),
        make_packument("extra", &["1.0.0"], "1.0.0").into(),
    );
    let mut manifest = PackageJson::default();
    for name in ["dbg", "low", "high"] {
        manifest.dependencies.insert(name.into(), "^1".into());
    }
    let dbg_variants = |graph: &LockfileGraph| -> BTreeSet<String> {
        graph
            .packages
            .keys()
            .filter(|key| key.starts_with("dbg@"))
            .cloned()
            .collect()
    };
    let root_dbg = |graph: &LockfileGraph| -> String {
        graph.importers["."]
            .iter()
            .find(|dep| dep.name == "dbg")
            .unwrap()
            .dep_path
            .clone()
    };

    let initial = resolver.resolve(&manifest, None).await.unwrap();
    let expected = BTreeSet::from([
        "dbg@1.0.0(color@1.0.0)".to_string(),
        "dbg@1.0.0(color@2.0.0)".to_string(),
    ]);
    assert_eq!(dbg_variants(&initial), expected);
    assert_eq!(root_dbg(&initial), "dbg@1.0.0(color@2.0.0)");

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    aube_lockfile::pnpm::write(&path, &initial, &manifest).unwrap();
    let existing = aube_lockfile::pnpm::parse(&path).unwrap();
    manifest.dependencies.insert("extra".into(), "^1".into());
    let graph = resolver.resolve(&manifest, Some(&existing)).await.unwrap();

    assert_eq!(dbg_variants(&graph), expected);
    assert_eq!(root_dbg(&graph), "dbg@1.0.0(color@2.0.0)");
}

/// When no provider in the graph satisfies the optional peer's range, the
/// peer pass can't rebind a context that has no provider nearby, so reuse
/// keeps the snapshot's saved binding rather than dropping it.
#[tokio::test]
async fn lockfile_reuse_keeps_out_of_range_optional_peer_binding() {
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    let mut host = make_packument("host", &["1.0.0"], "1.0.0");
    let meta = host.versions.get_mut("1.0.0").unwrap();
    meta.peer_dependencies.insert("peer".into(), "^3".into());
    meta.peer_dependencies_meta
        .insert("peer".into(), aube_registry::PeerDepMeta { optional: true });
    resolver.cache.insert("host".into(), host.into());
    resolver.cache.insert(
        "peer".into(),
        make_packument("peer", &["1.0.0", "2.0.0"], "2.0.0").into(),
    );
    for (name, deps) in [
        ("low", &[("peer", "^2"), ("host", "^1")][..]),
        ("holder", &[("peer", "^1")][..]),
    ] {
        let mut pkg = make_packument(name, &["1.0.0"], "1.0.0");
        let meta = pkg.versions.get_mut("1.0.0").unwrap();
        for (dep, range) in deps {
            meta.dependencies.insert((*dep).into(), (*range).into());
        }
        resolver.cache.insert(name.into(), pkg.into());
    }
    resolver.cache.insert(
        "extra".into(),
        make_packument("extra", &["1.0.0"], "1.0.0").into(),
    );
    let mut manifest = PackageJson::default();
    for name in ["host", "low", "holder", "peer"] {
        manifest.dependencies.insert(name.into(), "^1".into());
    }
    let root_host = |graph: &LockfileGraph| -> String {
        graph.importers["."]
            .iter()
            .find(|dep| dep.name == "host")
            .unwrap()
            .dep_path
            .clone()
    };

    let initial = resolver.resolve(&manifest, None).await.unwrap();
    assert_eq!(root_host(&initial), "host@1.0.0(peer@1.0.0)");
    assert!(initial.packages.contains_key("host@1.0.0(peer@2.0.0)"));

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    aube_lockfile::pnpm::write(&path, &initial, &manifest).unwrap();
    let existing = aube_lockfile::pnpm::parse(&path).unwrap();
    manifest.dependencies.remove("peer");
    manifest.dependencies.insert("extra".into(), "^1".into());
    let graph = resolver.resolve(&manifest, Some(&existing)).await.unwrap();

    assert_eq!(root_host(&graph), "host@1.0.0(peer@1.0.0)");
    assert!(graph.packages.contains_key("host@1.0.0(peer@2.0.0)"));
}

#[tokio::test]
async fn lockfile_reuse_optional_peer_refreshes_incomplete_packument() {
    assert_locked_optional_peer_metadata_refresh("network").await;
}

#[tokio::test]
async fn lockfile_reuse_optional_peer_replacement_provider_does_not_keep_old_target() {
    for dedupe in [false, true] {
        for metadata_available in [false, true] {
            let client = Arc::new(
                aube_registry::client::RegistryClient::new("http://127.0.0.1:0")
                    .with_network_mode(aube_registry::NetworkMode::Offline),
            );
            let mut resolver = Resolver::new(client).with_dedupe_peer_dependents(dedupe);
            let mut host = make_packument("host", &["1.0.0"], "1.0.0");
            let meta = host.versions.get_mut("1.0.0").unwrap();
            meta.peer_dependencies.insert("peer".into(), "*".into());
            meta.peer_dependencies_meta
                .insert("peer".into(), aube_registry::PeerDepMeta { optional: true });
            let mut holder = make_packument("holder", &["1.0.0"], "1.0.0");
            holder
                .versions
                .get_mut("1.0.0")
                .unwrap()
                .dependencies
                .insert("peer".into(), "2.0.0".into());
            for packument in [
                host,
                holder,
                make_packument("peer", &["1.0.0", "2.0.0"], "2.0.0"),
            ] {
                resolver
                    .cache
                    .insert(packument.name.clone(), packument.into());
            }
            let mut manifest = PackageJson::default();
            for name in ["host", "holder", "peer"] {
                manifest.dependencies.insert(name.into(), "1.0.0".into());
            }
            let initial = resolver.resolve(&manifest, None).await.unwrap();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("pnpm-lock.yaml");
            aube_lockfile::pnpm::write(&path, &initial, &manifest).unwrap();
            let existing = aube_lockfile::pnpm::parse(&path).unwrap();
            manifest.dependencies.remove("peer");
            if !metadata_available {
                resolver.cache.clear();
            }
            let outcome = resolver.resolve(&manifest, Some(&existing)).await;
            if !metadata_available {
                assert!(matches!(outcome, Err(Error::Registry(_, ref message))
                    if message.contains("offline")));
                continue;
            }
            let graph = outcome.unwrap();
            assert!(!graph_has_package(&graph, "peer", "1.0.0"));
            assert!(graph_has_package(&graph, "peer", "2.0.0"));
            let host = graph
                .packages
                .values()
                .find(|pkg| pkg.name == "host")
                .unwrap();
            assert_eq!(
                host.dependencies.get("peer").map(String::as_str),
                dedupe.then_some("2.0.0")
            );
            assert_eq!(host.optional_dependencies.contains_key("peer"), dedupe);
        }
    }
}

#[tokio::test]
async fn lockfile_reuse_optional_peer_refreshes_from_complete_offline_cache() {
    assert_locked_optional_peer_metadata_refresh("offline-cache").await;
}

#[tokio::test]
async fn lockfile_reuse_optional_peer_missing_locked_version_does_not_upgrade() {
    assert_locked_optional_peer_metadata_refresh("missing").await;
}

async fn assert_locked_optional_peer_metadata_refresh(source: &str) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut host = make_packument("host", &["1.0.0", "2.0.0"], "2.0.0");
    let meta = host.versions.get_mut("1.0.0").unwrap();
    meta.dependencies.insert("child".into(), "^1".into());
    meta.peer_dependencies.insert("peer".into(), "^1".into());
    meta.peer_dependencies_meta
        .insert("peer".into(), aube_registry::PeerDepMeta { optional: true });
    let body = serde_json::to_vec(&if source == "missing" {
        make_packument("host", &["2.0.0"], "2.0.0")
    } else {
        host.clone()
    })
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let requests = Arc::new(AtomicUsize::new(0));
    let server = {
        let requests = requests.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                requests.fetch_add(1, Ordering::Relaxed);
                let body = body.clone();
                tokio::spawn(async move {
                    let mut buf = [0_u8; 2048];
                    let _ = socket.read(&mut buf).await;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                    socket.write_all(&body).await.unwrap();
                });
            }
        })
    };
    let mut client = aube_registry::client::RegistryClient::new(&registry);
    let cache = tempfile::tempdir().unwrap();
    if source == "offline-cache" {
        client = client.with_network_mode(aube_registry::NetworkMode::Offline);
        client.seed_full_packument_cache("host", cache.path(), &host, None, None, true);
    }
    let mut resolver = Resolver::new(Arc::new(client));
    if source == "offline-cache" {
        resolver = resolver.with_packument_full_cache(cache.path().to_path_buf());
    }
    for packument in [
        host,
        make_packument("peer", &["1.0.0"], "1.0.0"),
        make_packument("child", &["1.0.0", "1.5.0"], "1.5.0"),
    ] {
        resolver
            .cache
            .insert(packument.name.clone(), packument.into());
    }
    let mut manifest = PackageJson::default();
    manifest.dependencies.insert("host".into(), "*".into());
    // Seed the old lock with only host@1 available. The manifest permits both
    // releases, but metadata refresh must retain the lockfile's selection.
    resolver
        .cache
        .get_mut("host")
        .unwrap()
        .versions
        .remove("2.0.0");
    manifest.dependencies.insert("peer".into(), "^1".into());
    let initial = resolver.resolve(&manifest, None).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    aube_lockfile::pnpm::write(&path, &initial, &manifest).unwrap();
    let existing = aube_lockfile::pnpm::parse(&path).unwrap();
    manifest.dependencies.remove("peer");
    resolver.cache.insert(
        "host".into(),
        make_packument("host", &["2.0.0"], "2.0.0").into(),
    );
    if source == "offline-cache" {
        resolver = resolver.with_minimum_release_age(Some(MinimumReleaseAge {
            minutes: 60,
            ..Default::default()
        }));
    }
    let cached_before =
        serde_json::to_value(resolver.cache["host"].materialize().unwrap()).unwrap();
    let outcome = resolver.resolve(&manifest, Some(&existing)).await;
    server.abort();
    if source == "missing" {
        assert!(matches!(outcome, Err(Error::Registry(_, ref message))
            if message.contains("version 1.0.0 is missing")));
        // The exact response and full fallback both lack the locked release.
        assert_eq!(requests.load(Ordering::Relaxed), 2);
        return;
    }
    let graph = outcome.expect("incomplete cached metadata must refresh the locked version");
    assert_eq!(
        requests.load(Ordering::Relaxed),
        usize::from(source == "network")
    );
    if source == "offline-cache" {
        assert_eq!(
            serde_json::to_value(resolver.cache["host"].materialize().unwrap()).unwrap(),
            cached_before,
            "hydration must not replace newer cache contents with an older disk inventory"
        );
    }
    assert!(graph_has_package(&graph, "host", "1.0.0"));
    assert!(!graph_has_package(&graph, "host", "2.0.0"));
    assert!(!graph_has_package(&graph, "peer", "1.0.0"));
    let host = graph
        .packages
        .values()
        .find(|pkg| pkg.name == "host")
        .unwrap();
    assert_eq!(host.dependencies["child"], "1.5.0");
}

#[tokio::test]
async fn lockfile_reuse_optional_peer_cold_conversion_keeps_required_type() {
    assert_cold_optional_peer_conversion(false).await;
}

#[tokio::test]
async fn lockfile_reuse_optional_peer_cold_conversion_keeps_optional_type() {
    assert_cold_optional_peer_conversion(true).await;
}

struct CountHostHook(Arc<std::sync::atomic::AtomicUsize>);

impl ReadPackageHook for CountHostHook {
    fn read_package<'a>(
        &'a mut self,
        pkg: VersionMetadata,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<VersionMetadata, String>> + Send + 'a>,
    > {
        if pkg.name == "host" {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        Box::pin(async move { Ok(pkg) })
    }
}

async fn assert_cold_optional_peer_conversion(optional: bool) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut host = make_packument("host", &["1.0.0"], "1.0.0");
    let meta = host.versions.get_mut("1.0.0").unwrap();
    if optional {
        meta.optional_dependencies
            .insert("peer".into(), "^1".into());
    } else {
        meta.dependencies.insert("peer".into(), "^1".into());
    }
    meta.peer_dependencies.insert("peer".into(), "*".into());
    meta.peer_dependencies_meta
        .insert("peer".into(), aube_registry::PeerDepMeta { optional: true });
    let body = serde_json::to_vec(&host).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let requests = Arc::new(AtomicUsize::new(0));
    let server = {
        let requests = requests.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                requests.fetch_add(1, Ordering::Relaxed);
                let body = body.clone();
                tokio::spawn(async move {
                    let mut buf = [0_u8; 2048];
                    let _ = socket.read(&mut buf).await;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                    socket.write_all(&body).await.unwrap();
                });
            }
        })
    };
    let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
    let mut resolver = Resolver::new(client).with_dedupe_peer_dependents(false);
    let mut holder = make_packument("holder", &["1.0.0"], "1.0.0");
    holder
        .versions
        .get_mut("1.0.0")
        .unwrap()
        .dependencies
        .insert("peer".into(), "^1".into());
    for packument in [host, holder, make_packument("peer", &["1.0.0"], "1.0.0")] {
        resolver
            .cache
            .insert(packument.name.clone(), packument.into());
    }
    let mut manifest = PackageJson::default();
    for alias in ["host-one", "host-two"] {
        manifest
            .dependencies
            .insert(alias.into(), "npm:host@^1".into());
    }
    manifest.dependencies.insert("holder".into(), "^1".into());
    let initial = resolver.resolve(&manifest, None).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let pnpm = dir.path().join("pnpm-lock.yaml");
    aube_lockfile::pnpm::write(&pnpm, &initial, &manifest).unwrap();
    let converted = aube_lockfile::pnpm::parse(&pnpm).unwrap();
    let npm = dir.path().join("package-lock.json");
    aube_lockfile::npm::write(&npm, &converted, &manifest).unwrap();
    let existing = aube_lockfile::npm::parse(&npm).unwrap();
    resolver.cache.clear();
    let hooks = Arc::new(AtomicUsize::new(0));
    resolver.read_package_hook = Some(Box::new(CountHostHook(hooks.clone())));
    let outcome = resolver.resolve(&manifest, Some(&existing)).await;
    server.abort();
    let graph = outcome.unwrap();
    for alias in ["host-one", "host-two"] {
        let host = graph
            .packages
            .values()
            .find(|pkg| pkg.name == alias)
            .unwrap();
        assert_eq!(host.dependencies["peer"], "1.0.0");
        assert_eq!(
            host.optional_dependencies.contains_key("peer"),
            optional,
            "{alias}: a cold cache must not change the real dependency type"
        );
    }
    assert_eq!(
        hooks.load(Ordering::SeqCst),
        1,
        "aliases share refreshed declarations"
    );
    assert_eq!(
        requests.load(Ordering::Relaxed),
        1,
        "aliases share the exact metadata fetch"
    );
}

#[tokio::test]
async fn lockfile_reuse_optional_peer_hydrates_registry_version_once_for_aliases() {
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    let mut host = make_packument("host", &["1.0.0"], "1.0.0");
    let meta = host.versions.get_mut("1.0.0").unwrap();
    meta.peer_dependencies.insert("peer".into(), "^1".into());
    meta.peer_dependencies_meta
        .insert("peer".into(), aube_registry::PeerDepMeta { optional: true });
    for packument in [host, make_packument("peer", &["1.0.0"], "1.0.0")] {
        resolver
            .cache
            .insert(packument.name.clone(), packument.into());
    }
    let mut manifest = PackageJson::default();
    for alias in ["host-one", "host-two"] {
        manifest
            .dependencies
            .insert(alias.into(), "npm:host@^1".into());
    }
    manifest.dependencies.insert("peer".into(), "^1".into());
    let initial = resolver.resolve(&manifest, None).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    aube_lockfile::pnpm::write(&path, &initial, &manifest).unwrap();
    let existing = aube_lockfile::pnpm::parse(&path).unwrap();
    manifest.dependencies.remove("peer");
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    resolver.read_package_hook = Some(Box::new(CountHostHook(calls.clone())));
    let graph = resolver.resolve(&manifest, Some(&existing)).await.unwrap();
    assert!(!graph_has_package(&graph, "peer", "1.0.0"));
    for alias in ["host-one", "host-two"] {
        assert!(graph_has_package(&graph, alias, "1.0.0"));
    }
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn lockfile_reuse_prefetched_declarations_hydrate_in_another_tasks_wait() {
    assert_prefetched_declarations_in_another_wait(false).await;
}

#[tokio::test]
async fn lockfile_reuse_prefetched_declarations_skip_hooks_for_skipped_optionals() {
    assert_prefetched_declarations_in_another_wait(true).await;
}

struct FailHostHook;

impl ReadPackageHook for FailHostHook {
    fn read_package<'a>(
        &'a mut self,
        pkg: VersionMetadata,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<VersionMetadata, String>> + Send + 'a>,
    > {
        let fail = pkg.name == "host";
        Box::pin(async move {
            if fail {
                Err("readPackage must not see a skipped package".to_string())
            } else {
                Ok(pkg)
            }
        })
    }
}

/// `skipped` locks host as an optional dependency for another platform, so
/// its task drops it before reading metadata and `readPackage` must never
/// see the prefetched declarations.
async fn assert_prefetched_declarations_in_another_wait(skipped: bool) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut host = make_packument("host", &["1.0.0"], "1.0.0");
    let meta = host.versions.get_mut("1.0.0").unwrap();
    meta.dependencies.insert("child".into(), "^1".into());
    meta.peer_dependencies.insert("peer".into(), "^1".into());
    meta.peer_dependencies_meta
        .insert("peer".into(), aube_registry::PeerDepMeta { optional: true });

    // `aaa` is new to the lockfile and comes slowly from the registry, so
    // its task is still waiting when host's prefetched declarations arrive
    // from disk. Every host request counts against the fix.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let host_requests = Arc::new(AtomicUsize::new(0));
    let server = {
        let host_requests = host_requests.clone();
        let aaa = serde_json::to_vec(&make_packument("aaa", &["1.0.0"], "1.0.0")).unwrap();
        let host = serde_json::to_vec(&host).unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let (aaa, host, host_requests) = (aaa.clone(), host.clone(), host_requests.clone());
                tokio::spawn(async move {
                    let mut buf = [0_u8; 2048];
                    let read = socket.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..read]);
                    let body = if request.contains("/host") {
                        host_requests.fetch_add(1, Ordering::Relaxed);
                        host
                    } else {
                        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                        aaa
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                    socket.write_all(&body).await.unwrap();
                });
            }
        })
    };

    let mut resolver = Resolver::new(Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    )));
    for packument in [
        host.clone(),
        make_packument("peer", &["1.0.0"], "1.0.0"),
        make_packument("child", &["1.0.0"], "1.0.0"),
    ] {
        resolver
            .cache
            .insert(packument.name.clone(), packument.into());
    }
    let mut manifest = PackageJson::default();
    if skipped {
        manifest
            .optional_dependencies
            .insert("host".into(), "*".into());
    } else {
        manifest.dependencies.insert("host".into(), "*".into());
    }
    manifest.dependencies.insert("peer".into(), "^1".into());
    let initial = resolver.resolve(&manifest, None).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    aube_lockfile::pnpm::write(&path, &initial, &manifest).unwrap();
    let mut existing = aube_lockfile::pnpm::parse(&path).unwrap();
    if skipped {
        for pkg in existing.packages.values_mut() {
            if pkg.name == "host" {
                pkg.os = vec!["unsupported-test-platform".into()].into();
            }
        }
    }
    manifest.dependencies.remove("peer");
    manifest.dependencies.insert("aaa".into(), "^1".into());

    let cache = tempfile::tempdir().unwrap();
    let client = aube_registry::client::RegistryClient::new(&registry);
    client.seed_full_packument_cache("host", cache.path(), &host, None, None, true);
    // A release-age policy reads publish times, which sends exact fetches
    // through the full disk cache.
    let mut resolver = Resolver::new(Arc::new(client))
        .with_packument_full_cache(cache.path().to_path_buf())
        .with_minimum_release_age(Some(MinimumReleaseAge {
            minutes: 60,
            ..Default::default()
        }));
    // The resolver already knows a newer host inventory that lacks the
    // locked release, so only the disk copy can supply its declarations.
    for packument in [
        make_packument("host", &["2.0.0"], "2.0.0"),
        make_packument("peer", &["1.0.0"], "1.0.0"),
        make_packument("child", &["1.0.0"], "1.0.0"),
    ] {
        resolver
            .cache
            .insert(packument.name.clone(), packument.into());
    }
    if skipped {
        resolver.read_package_hook = Some(Box::new(FailHostHook));
    }
    let graph = resolver.resolve(&manifest, Some(&existing)).await;
    server.abort();
    let graph = graph.unwrap();
    assert_eq!(graph_has_package(&graph, "host", "1.0.0"), !skipped);
    assert!(graph_has_package(&graph, "aaa", "1.0.0"));
    assert!(!graph_has_package(&graph, "peer", "1.0.0"));
    assert_eq!(
        host_requests.load(Ordering::Relaxed),
        0,
        "cached declarations must not trigger a live refresh"
    );
}

#[tokio::test]
async fn lockfile_reuse_reads_stale_abbreviated_cache_for_locked_declarations() {
    assert_stale_cache_supplies_locked_declarations(false).await;
}

#[tokio::test]
async fn lockfile_reuse_reads_stale_full_cache_for_locked_declarations() {
    assert_stale_cache_supplies_locked_declarations(true).await;
}

/// A published release never changes, so a cache entry past its max age
/// (as the bundled primer seeds them) still answers a locked version's
/// declarations. Only its version list can be stale, so the entry must
/// not become the resolver's inventory for the package either.
async fn assert_stale_cache_supplies_locked_declarations(needs_time: bool) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut host = make_packument("host", &["1.0.0"], "1.0.0");
    let meta = host.versions.get_mut("1.0.0").unwrap();
    meta.dependencies.insert("child".into(), "^1".into());
    meta.peer_dependencies.insert("peer".into(), "^1".into());
    meta.peer_dependencies_meta
        .insert("peer".into(), aube_registry::PeerDepMeta { optional: true });

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let host_requests = Arc::new(AtomicUsize::new(0));
    let server = {
        let host_requests = host_requests.clone();
        let host = serde_json::to_vec(&host).unwrap();
        let aaa = serde_json::to_vec(&make_packument("aaa", &["1.0.0"], "1.0.0")).unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let (aaa, host, host_requests) = (aaa.clone(), host.clone(), host_requests.clone());
                tokio::spawn(async move {
                    let mut buf = [0_u8; 2048];
                    let read = socket.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..read]);
                    let body = if request.contains("/host") {
                        host_requests.fetch_add(1, Ordering::Relaxed);
                        host
                    } else {
                        aaa
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                    socket.write_all(&body).await.unwrap();
                });
            }
        })
    };

    let mut resolver = Resolver::new(Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    )));
    for packument in [
        host.clone(),
        make_packument("peer", &["1.0.0"], "1.0.0"),
        make_packument("child", &["1.0.0"], "1.0.0"),
    ] {
        resolver
            .cache
            .insert(packument.name.clone(), packument.into());
    }
    let mut manifest = PackageJson::default();
    manifest.dependencies.insert("host".into(), "*".into());
    manifest.dependencies.insert("peer".into(), "^1".into());
    let initial = resolver.resolve(&manifest, None).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    aube_lockfile::pnpm::write(&path, &initial, &manifest).unwrap();
    let existing = aube_lockfile::pnpm::parse(&path).unwrap();
    manifest.dependencies.remove("peer");
    manifest.dependencies.insert("aaa".into(), "^1".into());

    let cache = tempfile::tempdir().unwrap();
    let client = aube_registry::client::RegistryClient::new(&registry);
    let mut resolver = if needs_time {
        client.seed_full_packument_cache("host", cache.path(), &host, None, None, false);
        Resolver::new(Arc::new(client))
            .with_packument_full_cache(cache.path().to_path_buf())
            .with_minimum_release_age(Some(MinimumReleaseAge {
                minutes: 60,
                ..Default::default()
            }))
    } else {
        client.seed_packument_cache("host", cache.path(), &host, None, None, false);
        // The default trust policy reads publish times unless the registry
        // puts them in abbreviated metadata.
        Resolver::new(Arc::new(client))
            .with_packument_cache(cache.path().to_path_buf())
            .with_registry_supports_time_field(true)
    };
    for packument in [
        make_packument("peer", &["1.0.0"], "1.0.0"),
        make_packument("child", &["1.0.0"], "1.0.0"),
    ] {
        resolver
            .cache
            .insert(packument.name.clone(), packument.into());
    }
    let graph = resolver.resolve(&manifest, Some(&existing)).await;
    server.abort();
    let graph = graph.unwrap();
    let host_pkg = graph
        .packages
        .values()
        .find(|pkg| pkg.name == "host")
        .expect("locked host stays in the graph");
    assert_eq!(host_pkg.version, "1.0.0");
    assert_eq!(host_pkg.dependencies["child"], "1.0.0");
    assert!(graph_has_package(&graph, "aaa", "1.0.0"));
    assert_eq!(
        host_requests.load(Ordering::Relaxed),
        0,
        "a stale cache entry must answer a locked release's declarations"
    );
    assert!(
        !resolver.cache.contains_key("host"),
        "a stale entry must not become the resolver's host inventory"
    );
}

#[tokio::test]
async fn lockfile_reuse_keeps_required_peer_missing_from_locked_edges() {
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);

    // npm lockfiles list a hoisted peer as its own package entry with no
    // edge from the dependent, so the dependent's locked `dependencies`
    // omit it. An optional peer stays out, as on a fresh resolve.
    let mut existing_pkgs: BTreeMap<String, LockedPackage> = BTreeMap::new();
    existing_pkgs.insert(
        "host@1.0.0".to_string(),
        LockedPackage {
            name: "host".to_string(),
            version: "1.0.0".to_string(),
            dep_path: "host@1.0.0".to_string(),
            peer_dependencies: [
                ("react".to_string(), "^18".to_string()),
                ("extra".to_string(), "^1".to_string()),
            ]
            .into(),
            peer_dependencies_meta: [(
                "extra".to_string(),
                aube_lockfile::PeerDepMeta { optional: true },
            )]
            .into(),
            ..Default::default()
        },
    );
    for (name, version) in [
        ("react", "18.2.0"),
        ("extra", "1.0.0"),
        ("loose-envify", "1.4.0"),
    ] {
        let dependencies = if name == "react" {
            [("loose-envify".to_string(), "1.4.0".to_string())].into()
        } else {
            BTreeMap::new()
        };
        existing_pkgs.insert(
            format!("{name}@{version}"),
            LockedPackage {
                name: name.to_string(),
                version: version.to_string(),
                dep_path: format!("{name}@{version}"),
                dependencies,
                ..Default::default()
            },
        );
    }
    let existing = LockfileGraph {
        packages: existing_pkgs,
        importers: BTreeMap::new(),
        settings: Default::default(),
        overrides: BTreeMap::new(),
        package_extensions_checksum: None,
        pnpmfile_checksum: None,
        ignored_optional_dependencies: BTreeSet::new(),
        times: BTreeMap::new(),
        skipped_optional_dependencies: BTreeMap::new(),
        catalogs: BTreeMap::new(),
        bun_config_version: None,
        patched_dependencies: BTreeMap::new(),
        trusted_dependencies: Vec::new(),
        runtimes: BTreeMap::new(),
        extra_fields: BTreeMap::new(),
        workspace_extra_fields: BTreeMap::new(),
    };

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("host".to_string(), "1.0.0".to_string());

    let graph = resolver
        .resolve(&manifest, Some(&existing))
        .await
        .expect("resolve failed");

    assert!(
        graph_has_package(&graph, "react", "18.2.0"),
        "required peer must survive lockfile reuse"
    );
    assert!(
        graph_has_package(&graph, "loose-envify", "1.4.0"),
        "the peer's own dependencies must survive too"
    );
    assert_eq!(
        graph.packages["react@18.2.0"]
            .dependencies
            .get("loose-envify")
            .map(String::as_str),
        Some("1.4.0"),
    );
    assert!(
        !graph_has_package(&graph, "extra", "1.0.0"),
        "optional peer must not be pulled in"
    );
}

#[tokio::test]
async fn tarball_parent_resolves_absolute_file_children() {
    for tarball in [false, true] {
        for exclude in [false, true] {
            let (dir, manifest) = tarball_parent_fixture(tarball, true);
            let policy = DependencyPolicy {
                block_exotic_subdeps: exclude,
                block_exotic_subdeps_exclude: if exclude {
                    crate::trust::ExoticSubdepAllowlist::parse_lossy(["child"]).0
                } else {
                    Default::default()
                },
                ..Default::default()
            };
            let client = Arc::new(aube_registry::client::RegistryClient::new(
                "http://127.0.0.1:0",
            ));
            let mut resolver = Resolver::new(client)
                .with_project_root(dir.path().to_path_buf())
                .with_dependency_policy(policy);
            let graph = resolver.resolve(&manifest, None).await.unwrap();
            let host = graph.packages.values().find(|p| p.name == "host").unwrap();
            let child = graph.packages.values().find(|p| p.name == "child").unwrap();
            assert_eq!(child.version, "1.0.0");
            assert_eq!(
                host.dependencies["child"],
                child.dep_path.strip_prefix("child@").unwrap()
            );
            assert_eq!(
                matches!(child.local_source, Some(LocalSource::Tarball(_))),
                tarball
            );
        }
    }
}

#[tokio::test]
async fn tarball_parent_blocks_untrusted_absolute_file_child() {
    let (dir, manifest) = tarball_parent_fixture(true, true);
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client).with_project_root(dir.path().to_path_buf());
    assert!(matches!(
        resolver.resolve(&manifest, None).await,
        Err(Error::BlockedExoticSubdep(details)) if details.name == "child"
    ));
}

#[tokio::test]
async fn tarball_parent_rejects_unanchored_relative_file_child() {
    for tarball in [false, true] {
        let (dir, manifest) = tarball_parent_fixture(tarball, false);
        let client = Arc::new(aube_registry::client::RegistryClient::new(
            "http://127.0.0.1:0",
        ));
        let mut resolver = Resolver::new(client)
            .with_project_root(dir.path().to_path_buf())
            .with_dependency_policy(DependencyPolicy {
                block_exotic_subdeps: false,
                ..Default::default()
            });
        assert!(matches!(
            resolver.resolve(&manifest, None).await,
            Err(Error::Registry(name, message))
                if name == "child" && message.contains("without the parent package source root")
        ));
    }
}

fn tarball_parent_fixture(tarball: bool, absolute: bool) -> (tempfile::TempDir, PackageJson) {
    let dir = tempfile::tempdir().unwrap();
    let child_manifest = r#"{"name":"child","version":"1.0.0"}"#;
    let child = if tarball {
        let path = dir.path().join("child.tgz");
        write_manifest_tarball(&path, child_manifest);
        path
    } else {
        let path = dir.path().join("child");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("package.json"), child_manifest).unwrap();
        path
    };
    let child_path = if absolute {
        child.as_path()
    } else {
        std::path::Path::new(child.file_name().unwrap())
    };
    let host_manifest = serde_json::json!({
        "name": "host", "version": "1.0.0",
        "dependencies": {"child": format!("file:{}", child_path.display())}
    });
    write_manifest_tarball(&dir.path().join("host.tgz"), &host_manifest.to_string());
    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("host".into(), "file:host.tgz".into());
    (dir, manifest)
}

fn write_manifest_tarball(path: &std::path::Path, manifest: &str) {
    let archive = std::fs::File::create(path).unwrap();
    let gzip = flate2::write::GzEncoder::new(archive, flate2::Compression::default());
    let mut tar = tar::Builder::new(gzip);
    let mut header = tar::Header::new_gnu();
    header.set_size(manifest.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    tar.append_data(&mut header, "package/package.json", manifest.as_bytes())
        .unwrap();
    tar.into_inner().unwrap().finish().unwrap();
}

#[tokio::test]
async fn lockfile_reuse_skips_local_peer_edge_supplied_by_importer() {
    let dir = tempfile::tempdir().unwrap();
    let react_dir = dir.path().join("deps/react");
    std::fs::create_dir_all(&react_dir).unwrap();
    std::fs::write(
        react_dir.join("package.json"),
        r#"{"name":"react","version":"18.0.0"}"#,
    )
    .unwrap();
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client).with_project_root(dir.path().to_path_buf());

    let mut existing = LockfileGraph::default();
    existing.packages.insert(
        "host@1.0.0".to_string(),
        LockedPackage {
            name: "host".to_string(),
            version: "1.0.0".to_string(),
            dep_path: "host@1.0.0".to_string(),
            dependencies: [("react".to_string(), "file:deps/react".to_string())].into(),
            peer_dependencies: [("react".to_string(), "*".to_string())].into(),
            ..Default::default()
        },
    );

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("host".to_string(), "1.0.0".to_string());
    manifest
        .dependencies
        .insert("react".to_string(), "file:deps/react".to_string());

    let graph = resolver
        .resolve(&manifest, Some(&existing))
        .await
        .expect("a local peer supplied by the importer must not be re-resolved as a transitive");
    let host = graph
        .packages
        .values()
        .find(|p| p.name == "host")
        .expect("host resolved");
    let react = host
        .dependencies
        .get("react")
        .expect("peer pass must wire the importer's react into host");
    let importer_react = graph.importers["."]
        .iter()
        .find(|d| d.name == "react")
        .expect("importer react");
    assert_eq!(importer_react.dep_path, format!("react@{react}"));
}

// Bun and yarn parsers store transitive deps in `pkg.dependencies`
// using the full dep_path form (`is-number@6.0.0`), while pnpm uses
// bare versions (`6.0.0`). The resolver's lockfile-reuse path
// previously used the dep value verbatim as a semver range, which
// hard-failed on bun/yarn lockfiles with a malformed range like
// `is-number@6.0.0`. Strip the `name@` prefix before treating the
// value as a range.
#[tokio::test]
async fn lockfile_reuse_handles_name_at_version_dep_form() {
    let is_number = make_packument("is-number", &["6.0.0", "7.0.0"], "7.0.0");
    let mut is_odd = make_packument("is-odd", &["3.0.1"], "3.0.1");
    is_odd
        .versions
        .get_mut("3.0.1")
        .unwrap()
        .dependencies
        .insert("is-number".to_string(), "^6.0.0".to_string());

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver
        .cache
        .insert("is-number".to_string(), is_number.into());
    resolver.cache.insert("is-odd".to_string(), is_odd.into());

    // Mimic the bun/yarn parser: `dependencies` value is the full
    // dep_path, not a bare version.
    let mut existing_pkgs: BTreeMap<String, LockedPackage> = BTreeMap::new();
    existing_pkgs.insert(
        "is-odd@3.0.1".to_string(),
        LockedPackage {
            name: "is-odd".to_string(),
            version: "3.0.1".to_string(),
            dep_path: "is-odd@3.0.1".to_string(),
            dependencies: [("is-number".to_string(), "is-number@6.0.0".to_string())].into(),
            ..Default::default()
        },
    );
    existing_pkgs.insert(
        "is-number@6.0.0".to_string(),
        LockedPackage {
            name: "is-number".to_string(),
            version: "6.0.0".to_string(),
            dep_path: "is-number@6.0.0".to_string(),
            ..Default::default()
        },
    );
    let existing = LockfileGraph {
        packages: existing_pkgs,
        ..Default::default()
    };

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("is-odd".to_string(), "3.0.1".to_string());

    let graph = resolver
        .resolve(&manifest, Some(&existing))
        .await
        .expect("resolve failed");

    assert!(graph_has_package(&graph, "is-odd", "3.0.1"));
    assert!(
        graph_has_package(&graph, "is-number", "6.0.0"),
        "transitive must reuse the locked 6.0.0, not fail or pick 7.0.0"
    );
}

// A fresh resolve must stash the packument's `deprecated` reason on the
// LockedPackage (via `extra_meta`) so the pnpm/aube lockfile writer can
// emit pnpm's `deprecated:` field. Without this the reason is dropped
// and aube's lockfile drifts from pnpm's for every deprecated dep.
#[tokio::test]
async fn fresh_resolve_records_deprecated_reason_on_extra_meta() {
    let mut foo = make_packument("foo", &["1.0.0"], "1.0.0");
    foo.versions.get_mut("1.0.0").unwrap().deprecated = Some("use bar instead".to_string());

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver.cache.insert("foo".to_string(), foo.into());

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("foo".to_string(), "1.0.0".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("resolve failed");

    let foo_pkg = graph.packages.get("foo@1.0.0").expect("foo resolved");
    assert_eq!(
        foo_pkg
            .extra_meta
            .get("deprecated")
            .and_then(|v| v.as_str()),
        Some("use bar instead"),
        "fresh resolve must record the deprecation reason on extra_meta"
    );
}

// A string-form `bin` is named after the real package without its scope,
// the key npm and bun write (`@scope/tool` -> `tool`), and an alias keeps
// the registry name rather than the alias.
#[tokio::test]
async fn string_bin_is_named_after_unscoped_real_package() {
    let mut scoped = make_packument("@fixture/metadata", &["1.0.0"], "1.0.0");
    scoped
        .versions
        .get_mut("1.0.0")
        .unwrap()
        .bin
        .insert(String::new(), "./cli.js".to_string());

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver
        .cache
        .insert("@fixture/metadata".to_string(), scoped.into());

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("@fixture/metadata".to_string(), "1.0.0".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("resolve failed");

    let bin = &graph.packages["@fixture/metadata@1.0.0"].bin;
    assert_eq!(bin.len(), 1);
    assert_eq!(bin.get("metadata").map(String::as_str), Some("./cli.js"));
}

// A fresh resolve must carry the packument's `hasInstallScript` onto the
// LockedPackage (via `extra_meta`) so the npm writer flags new entries;
// `npm ci` skips a dependency's postinstall when the flag is missing.
#[tokio::test]
async fn fresh_resolve_records_has_install_script_on_extra_meta() {
    let mut foo = make_packument("foo", &["1.0.0"], "1.0.0");
    foo.versions.get_mut("1.0.0").unwrap().has_install_script = true;
    let bar = make_packument("bar", &["1.0.0"], "1.0.0");

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver.cache.insert("foo".to_string(), foo.into());
    resolver.cache.insert("bar".to_string(), bar.into());

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("foo".to_string(), "1.0.0".to_string());
    manifest
        .dependencies
        .insert("bar".to_string(), "1.0.0".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("resolve failed");

    assert_eq!(
        graph.packages["foo@1.0.0"]
            .extra_meta
            .get("hasInstallScript"),
        Some(&serde_json::Value::Bool(true))
    );
    assert!(
        !graph.packages["bar@1.0.0"]
            .extra_meta
            .contains_key("hasInstallScript")
    );
}

// `allowedDeprecatedVersions` only silences the install *warning* — it
// must not strip the `deprecated:` field from the lockfile. pnpm keeps
// recording the reason on the package entry regardless, so the resolver
// stores the raw packument message rather than the warning-gated one.
#[tokio::test]
async fn deprecated_reason_recorded_even_when_warning_suppressed() {
    let mut foo = make_packument("foo", &["1.0.0"], "1.0.0");
    foo.versions.get_mut("1.0.0").unwrap().deprecated = Some("use bar instead".to_string());

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client).with_dependency_policy(DependencyPolicy {
        allowed_deprecated_versions: [("foo".to_string(), "*".to_string())].into_iter().collect(),
        ..Default::default()
    });
    resolver.cache.insert("foo".to_string(), foo.into());

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("foo".to_string(), "1.0.0".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("resolve failed");

    let foo_pkg = graph.packages.get("foo@1.0.0").expect("foo resolved");
    assert_eq!(
        foo_pkg
            .extra_meta
            .get("deprecated")
            .and_then(|v| v.as_str()),
        Some("use bar instead"),
        "lockfile must record deprecated even when the warning is suppressed"
    );
}

// ===== peersSuffixMaxLength =====
//
// Helpers exercised directly: `effective_peer_suffix` for the pnpm
// format invariant; `apply_peer_contexts` for the integration path
// that reads the cap and decides whether to swap the suffix.

#[test]
fn effective_peer_suffix_hashes_to_pnpm_parenthesized_form() {
    // Cap of 0 forces hashing of any non-empty body. pnpm's
    // `createPeerDepGraphHash` wraps the short hash in a single
    // `(...)`, never a bare `_<hex>` marker.
    let out = effective_peer_suffix("(react@18.2.0)", 0);
    assert!(
        out.starts_with('(') && out.ends_with(')'),
        "parens: {out:?}"
    );
    let inner = &out[1..out.len() - 1];
    // `createShortHash` = sha256 hex truncated to 32 chars.
    assert_eq!(inner.len(), 32, "expected 32 hex chars: {out:?}");
    assert!(
        inner
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
        "expected lowercase hex inside parens: {out:?}"
    );
    // The hash input is the body (suffix without the outer parens),
    // matching pnpm's `dirName = peers.join(')(')`.
    assert_eq!(
        out,
        effective_peer_suffix("(react@18.2.0)", 0),
        "stable output"
    );
    assert!(is_hashed_peer_suffix(&out), "must be recognized as hashed");
}

#[test]
fn effective_peer_suffix_is_identity_within_cap() {
    // Within the cap the suffix is returned verbatim (the common case).
    let suffix = "(react@18.2.0)(redux@4.0.5)";
    assert_eq!(effective_peer_suffix(suffix, 1000), suffix);
    assert!(!is_hashed_peer_suffix(suffix), "real peers aren't hashed");
}

// Small cap forces the suffix to collapse to `(<short-hash>)`. Uses the
// nested-peer fixture that already proves correct behavior at the
// default cap — same fixture, different cap, different output.
#[test]
fn peer_suffix_is_hashed_when_exceeding_cap() {
    let mut consumer = mk_locked(
        "consumer",
        "1.0.0",
        &[("adapter", "1.0.0"), ("core", "1.0.0")],
        &[("adapter", "^1"), ("core", "^1")],
    );
    consumer.dep_path = "consumer@1.0.0".to_string();
    let mut adapter = mk_locked("adapter", "1.0.0", &[("core", "1.0.0")], &[("core", "^1")]);
    adapter.dep_path = "adapter@1.0.0".to_string();
    let core = mk_locked("core", "1.0.0", &[], &[]);

    let mut packages = BTreeMap::new();
    packages.insert("consumer@1.0.0".to_string(), consumer);
    packages.insert("adapter@1.0.0".to_string(), adapter);
    packages.insert("core@1.0.0".to_string(), core);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "consumer".to_string(),
            dep_path: "consumer@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };

    // Cap of 10 bytes is smaller than any realistic suffix.
    let options = PeerContextOptions {
        peers_suffix_max_length: 10,
        ..PeerContextOptions::default()
    };
    let out = apply_peer_contexts(graph, &options).expect("test graph should converge");

    // At least one package should have a hashed suffix. The outer
    // `consumer` package is the one most likely to overflow (nested
    // suffix `(adapter@1.0.0(core@1.0.0))(core@1.0.0)` = 42 bytes).
    let consumer_key = out
        .packages
        .keys()
        .find(|k| k.starts_with("consumer@1.0.0"))
        .cloned()
        .expect("consumer@1.0.0 variant missing");
    let suffix = consumer_key.strip_prefix("consumer@1.0.0").unwrap();
    assert!(
        is_hashed_peer_suffix(suffix),
        "expected parenthesized hashed suffix (<32-hex>), got {suffix:?} from {consumer_key:?}"
    );
}

// Default cap leaves the nested form byte-identical to pre-cap output.
// Regression guard: the wiring must not change behavior when the cap
// isn't hit — which is the overwhelmingly common case.
#[test]
fn peer_suffix_unchanged_when_within_cap() {
    let mut consumer = mk_locked(
        "consumer",
        "1.0.0",
        &[("adapter", "1.0.0"), ("core", "1.0.0")],
        &[("adapter", "^1"), ("core", "^1")],
    );
    consumer.dep_path = "consumer@1.0.0".to_string();
    let mut adapter = mk_locked("adapter", "1.0.0", &[("core", "1.0.0")], &[("core", "^1")]);
    adapter.dep_path = "adapter@1.0.0".to_string();
    let core = mk_locked("core", "1.0.0", &[], &[]);

    let mut packages = BTreeMap::new();
    packages.insert("consumer@1.0.0".to_string(), consumer);
    packages.insert("adapter@1.0.0".to_string(), adapter);
    packages.insert("core@1.0.0".to_string(), core);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "consumer".to_string(),
            dep_path: "consumer@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let out = apply_peer_contexts(graph, &PeerContextOptions::default())
        .expect("test graph should converge");

    // The nested-peer test's expected key must still be produced.
    assert!(
        out.packages
            .contains_key("consumer@1.0.0(adapter@1.0.0(core@1.0.0))(core@1.0.0)"),
        "default cap corrupted output: {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
}

// Fresh resolve: when the root manifest carries
// `"odd-alias": "npm:is-odd@3.0.1"`, the resolver must emit the
// graph keyed by the *alias* and stash the real registry name in
// `alias_of`. Before this fix, `task.name` was clobbered to
// `is-odd` at the `npm:` rewrite site, which collapsed
// `node_modules/odd-alias/` to `node_modules/is-odd/` and broke
// `require("odd-alias")` at runtime.
#[tokio::test]
async fn fresh_resolve_preserves_npm_alias_as_folder_name() {
    let is_odd = make_packument("is-odd", &["3.0.1"], "3.0.1");

    // Pre-seed the cache under the *real* package name — the
    // whole point of the fix is that the registry fetch keys by
    // the real name (`is-odd`), not the alias-qualified
    // `odd-alias` that would 404 the registry.
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver.cache.insert("is-odd".to_string(), is_odd.into());

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("odd-alias".to_string(), "npm:is-odd@3.0.1".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("alias resolve failed");

    // Graph key and `LockedPackage.name` both carry the alias —
    // that's what the linker drops into `node_modules/` and what
    // any `require("odd-alias")` walks to.
    let pkg = graph
        .packages
        .get("odd-alias@3.0.1")
        .expect("aliased package must be keyed by the alias dep_path");
    assert_eq!(pkg.name, "odd-alias");
    assert_eq!(pkg.version, "3.0.1");
    assert_eq!(pkg.alias_of.as_deref(), Some("is-odd"));
    assert_eq!(pkg.registry_name(), "is-odd");

    // No stray `is-odd@3.0.1` entry from the rewrite leaking the
    // real name past the alias boundary.
    assert!(!graph.packages.contains_key("is-odd@3.0.1"));

    let root = graph.importers.get(".").unwrap();
    assert_eq!(root.len(), 1);
    assert_eq!(root[0].name, "odd-alias");
    assert_eq!(root[0].dep_path, "odd-alias@3.0.1");
}

// Catalog expansion happens before npm alias parsing. A versionless
// scoped alias such as `npm:@popperjs/core` must treat the leading `@`
// as the scope sigil and default its range to `latest`; otherwise the
// remainder (`popperjs/core`) is mistaken for GitHub shorthand.
#[tokio::test]
async fn fresh_resolve_handles_versionless_scoped_npm_alias_from_catalog() {
    let popper = make_packument("@popperjs/core", &["2.11.8"], "2.11.8");

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut catalogs: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    catalogs
        .entry("default".to_string())
        .or_default()
        .insert("popper2".to_string(), "npm:@popperjs/core".to_string());
    let mut resolver = Resolver::new(client).with_catalogs(catalogs);
    resolver
        .cache
        .insert("@popperjs/core".to_string(), popper.into());

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("popper2".to_string(), "catalog:".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("versionless scoped catalog alias should resolve from npm");

    let pkg = graph
        .packages
        .get("popper2@2.11.8")
        .expect("catalog alias must retain its user-facing package name");
    assert_eq!(pkg.name, "popper2");
    assert_eq!(pkg.version, "2.11.8");
    assert_eq!(pkg.alias_of.as_deref(), Some("@popperjs/core"));
    assert_eq!(pkg.registry_name(), "@popperjs/core");
    assert!(!graph.packages.contains_key("@popperjs/core@2.11.8"));

    let catalog = graph.catalogs.get("default").unwrap();
    let entry = catalog.get("popper2").unwrap();
    assert_eq!(entry.specifier, "npm:@popperjs/core");
    assert_eq!(entry.version, "2.11.8");
    assert_eq!(
        graph.importers["."][0].specifier.as_deref(),
        Some("catalog:"),
        "an ordinary catalog dependency keeps its manifest specifier"
    );
}

#[tokio::test]
async fn catalog_override_records_pnpm_resolved_lockfile_shape() {
    let is_number = make_packument("is-number", &["7.0.0"], "7.0.0");
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let catalogs = BTreeMap::from([(
        "default".to_string(),
        BTreeMap::from([
            ("is-number".to_string(), "7.0.0".to_string()),
            ("123numeric".to_string(), "1.0.0".to_string()),
        ]),
    )]);
    let overrides = BTreeMap::from([
        ("is-number".to_string(), "catalog:".to_string()),
        (
            "parent/is-number@>=7.0.0".to_string(),
            "catalog:".to_string(),
        ),
        ("parent@^1>123numeric".to_string(), "catalog:".to_string()),
    ]);
    let mut resolver = Resolver::new(client)
        .with_catalogs(catalogs)
        .with_overrides(overrides);
    resolver
        .cache
        .insert("is-number".to_string(), is_number.into());

    let mut manifest = PackageJson::default();
    manifest
        .dev_dependencies
        .insert("is-number".to_string(), "catalog:".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("catalog override should resolve");

    assert_eq!(graph.overrides["is-number"], "7.0.0");
    assert_eq!(graph.overrides["parent/is-number@>=7.0.0"], "7.0.0");
    assert_eq!(graph.overrides["parent@^1>123numeric"], "1.0.0");
    let dep = &graph.importers["."][0];
    assert_eq!(dep.name, "is-number");
    assert_eq!(dep.specifier.as_deref(), Some("7.0.0"));
}

// pnpm drops a `catalogs:` entry whose range an override replaced, so the
// lockfile only lists catalog values that actually drove resolution.
#[tokio::test]
async fn overridden_catalog_entry_is_not_recorded_in_lockfile_catalogs() {
    let is_number = make_packument("is-number", &["6.0.0", "7.0.0"], "7.0.0");
    let is_odd = make_packument("is-odd", &["3.0.1"], "3.0.1");
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let catalogs = BTreeMap::from([(
        "default".to_string(),
        BTreeMap::from([
            ("is-number".to_string(), "^7.0.0".to_string()),
            ("is-odd".to_string(), "^3.0.1".to_string()),
        ]),
    )]);
    let overrides = BTreeMap::from([("is-number".to_string(), "6.0.0".to_string())]);
    let mut resolver = Resolver::new(client)
        .with_catalogs(catalogs)
        .with_overrides(overrides);
    resolver
        .cache
        .insert("is-number".to_string(), is_number.into());
    resolver.cache.insert("is-odd".to_string(), is_odd.into());

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("is-number".to_string(), "catalog:".to_string());
    manifest
        .dependencies
        .insert("is-odd".to_string(), "catalog:".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("overridden catalog dep should resolve");

    let default = &graph.catalogs["default"];
    assert!(default.contains_key("is-odd"));
    assert!(!default.contains_key("is-number"));
}

#[tokio::test]
async fn equal_valued_override_still_drops_catalog_entry_from_lockfile_catalogs() {
    let is_odd = make_packument("is-odd", &["3.0.1"], "3.0.1");
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let catalogs = BTreeMap::from([(
        "default".to_string(),
        BTreeMap::from([("is-odd".to_string(), "^3.0.1".to_string())]),
    )]);
    let overrides = BTreeMap::from([("is-odd".to_string(), "^3.0.1".to_string())]);
    let mut resolver = Resolver::new(client)
        .with_catalogs(catalogs)
        .with_overrides(overrides);
    resolver.cache.insert("is-odd".to_string(), is_odd.into());

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("is-odd".to_string(), "catalog:".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("equal-valued override should resolve");

    assert!(!graph.catalogs.contains_key("default"));
}

fn catalog_override_resolver(
    catalog: &[(&str, &str)],
    overrides: &[(&str, &str)],
    packuments: Vec<Packument>,
) -> Resolver {
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let catalogs = BTreeMap::from([(
        "default".to_string(),
        catalog
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
    )]);
    let overrides = overrides
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let mut resolver = Resolver::new(client)
        .with_catalogs(catalogs)
        .with_overrides(overrides);
    for p in packuments {
        resolver.cache.insert(p.name.clone(), p.into());
    }
    resolver
}

// pnpm matches override selectors against the declared specifier before
// expanding catalogs, so `is-odd@^3` never intersects `catalog:` and the
// importer keeps `specifier: 'catalog:'` (pnpm 12.9.1 rejects a lockfile
// recording `3.0.1` there as outdated).
#[tokio::test]
async fn ranged_catalog_override_keeps_catalog_specifier() {
    let mut resolver = catalog_override_resolver(
        &[("is-odd", "3.0.1")],
        &[("is-odd@^3", "catalog:")],
        vec![make_packument("is-odd", &["3.0.1"], "3.0.1")],
    );
    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("is-odd".to_string(), "catalog:".to_string());

    let graph = resolver.resolve(&manifest, None).await.unwrap();

    let dep = &graph.importers["."][0];
    assert_eq!(dep.specifier.as_deref(), Some("catalog:"));
    assert_eq!(graph.catalogs["default"]["is-odd"].version, "3.0.1");
}

#[tokio::test]
async fn ranged_override_does_not_replace_catalog_declaration() {
    let mut resolver = catalog_override_resolver(
        &[("is-odd", "3.0.1")],
        &[("is-odd@^3", "3.0.0")],
        vec![make_packument("is-odd", &["3.0.0", "3.0.1"], "3.0.1")],
    );
    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("is-odd".to_string(), "catalog:".to_string());

    let graph = resolver.resolve(&manifest, None).await.unwrap();

    let dep = &graph.importers["."][0];
    assert_eq!(dep.specifier.as_deref(), Some("catalog:"));
    assert!(graph.packages.contains_key("is-odd@3.0.1"));
    assert!(!graph.packages.contains_key("is-odd@3.0.0"));
    assert!(graph.catalogs["default"].contains_key("is-odd"));
}

// pnpm expands a `catalog:` override value when it reads the config, so
// the catalog entry it points at only lands in `catalogs:` when a
// `catalog:` dependency references it.
#[tokio::test]
async fn catalog_override_value_is_not_recorded_in_lockfile_catalogs() {
    let mut is_odd = make_packument("is-odd", &["3.0.1"], "3.0.1");
    is_odd
        .versions
        .get_mut("3.0.1")
        .unwrap()
        .dependencies
        .insert("is-number".to_string(), "^7.0.0".to_string());
    // The transitive range differs from the catalog entry, so the
    // resolved 6.0.0 proves the override applied.
    let mut resolver = catalog_override_resolver(
        &[("is-odd", "3.0.1"), ("is-number", "^6.0.0")],
        &[("is-number", "catalog:")],
        vec![
            is_odd,
            make_packument("is-number", &["6.0.0", "7.0.0"], "7.0.0"),
        ],
    );
    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("is-odd".to_string(), "catalog:".to_string());

    let graph = resolver.resolve(&manifest, None).await.unwrap();

    assert!(graph.packages.contains_key("is-number@6.0.0"));
    assert!(!graph.packages.contains_key("is-number@7.0.0"));
    let default = &graph.catalogs["default"];
    assert!(default.contains_key("is-odd"));
    assert!(!default.contains_key("is-number"));
}

#[tokio::test]
async fn unranged_catalog_override_on_catalog_dep_drops_catalog_entry() {
    let mut resolver = catalog_override_resolver(
        &[("is-odd", "3.0.1")],
        &[("is-odd", "catalog:")],
        vec![make_packument("is-odd", &["3.0.1"], "3.0.1")],
    );
    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("is-odd".to_string(), "catalog:".to_string());

    let graph = resolver.resolve(&manifest, None).await.unwrap();

    assert_eq!(graph.importers["."][0].specifier.as_deref(), Some("3.0.1"));
    assert!(!graph.catalogs.contains_key("default"));
}

#[tokio::test]
async fn skipped_optional_override_keeps_raw_manifest_specifier() {
    let mut optional = make_packument("platform-only", &["7.0.0"], "7.0.0");
    let unsupported_os = if cfg!(target_os = "macos") {
        "linux"
    } else {
        "darwin"
    };
    optional.versions.get_mut("7.0.0").unwrap().os = vec![unsupported_os.to_string()];

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let overrides = BTreeMap::from([("platform-only".to_string(), "7.0.0".to_string())]);
    let mut resolver = Resolver::new(client).with_overrides(overrides);
    resolver
        .cache
        .insert("platform-only".to_string(), optional.into());

    let mut manifest = PackageJson::default();
    manifest
        .optional_dependencies
        .insert("platform-only".to_string(), "^6.0.0".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("platform-skipped override should resolve");

    assert_eq!(
        graph.skipped_optional_dependencies["."]["platform-only"], "^6.0.0",
        "skipped-optional drift metadata must keep the manifest value"
    );
}

// Catalog-aliased dep + override targeting the original (alias) name
// with a bare-range replacement. Based on the pnpm/pnpm
// `js-yaml: npm:@zkochan/js-yaml@0.0.11` catalog: the catalog rewrites
// js-yaml to the @zkochan package, then the override fires by
// user-facing name and replaces the range with `^3.14.2`. Without
// clearing `task.real_name` in the override path, the resolver kept
// fetching `@zkochan/js-yaml`'s packument and bailed with "no version
// of js-yaml matches range ^3.14.2". The selector is unversioned: a
// version-qualified one never matches a `catalog:` declaration (see
// `ranged_override_does_not_replace_catalog_declaration`).
#[tokio::test]
async fn override_with_bare_range_undoes_prior_catalog_alias() {
    let real_js_yaml = make_packument("js-yaml", &["3.14.2"], "3.14.2");
    let aliased = make_packument("@zkochan/js-yaml", &["0.0.11"], "0.0.11");

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut catalogs: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    catalogs.entry("default".to_string()).or_default().insert(
        "js-yaml".to_string(),
        "npm:@zkochan/js-yaml@0.0.11".to_string(),
    );
    let mut overrides: BTreeMap<String, String> = BTreeMap::new();
    overrides.insert("js-yaml".to_string(), "^3.14.2".to_string());

    let mut resolver = Resolver::new(client)
        .with_catalogs(catalogs)
        .with_overrides(overrides);
    resolver
        .cache
        .insert("js-yaml".to_string(), real_js_yaml.into());
    resolver
        .cache
        .insert("@zkochan/js-yaml".to_string(), aliased.into());

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("js-yaml".to_string(), "catalog:".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("override should redirect back to real js-yaml");

    let pkg = graph
        .packages
        .get("js-yaml@3.14.2")
        .expect("override target must resolve to real js-yaml@3.14.2");
    assert_eq!(pkg.name, "js-yaml");
    assert_eq!(pkg.version, "3.14.2");
    assert!(
        pkg.alias_of.is_none(),
        "bare-range override must clear the prior npm: alias, got alias_of={:?}",
        pkg.alias_of,
    );
    assert!(!graph.packages.contains_key("js-yaml@0.0.11"));
    assert!(!graph.packages.contains_key("@zkochan/js-yaml@0.0.11"));
    assert_eq!(
        graph.importers["."][0].specifier.as_deref(),
        Some("^3.14.2"),
        "a firing override rewrites the direct importer specifier"
    );
}

#[tokio::test]
async fn fresh_resolve_preserves_jsr_name_as_folder_name() {
    let jsr_collections = make_packument("@jsr/std__collections", &["1.1.6"], "1.1.6");

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver
        .cache
        .insert("@jsr/std__collections".to_string(), jsr_collections.into());

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("@std/collections".to_string(), "jsr:^1.1.6".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("jsr resolve failed");

    let pkg = graph
        .packages
        .get("@std/collections@1.1.6")
        .expect("jsr package must be keyed by the user-facing dep_path");
    assert_eq!(pkg.name, "@std/collections");
    assert_eq!(pkg.version, "1.1.6");
    assert_eq!(pkg.alias_of.as_deref(), Some("@jsr/std__collections"));
    assert_eq!(pkg.registry_name(), "@jsr/std__collections");
    assert!(
        pkg.tarball_url
            .as_deref()
            .is_some_and(|url| url.contains("@jsr/std__collections")),
        "JSR resolver output must preserve dist.tarball"
    );
    assert!(!graph.packages.contains_key("@jsr/std__collections@1.1.6"));

    let root = graph.importers.get(".").unwrap();
    assert_eq!(root.len(), 1);
    assert_eq!(root[0].name, "@std/collections");
    assert_eq!(root[0].dep_path, "@std/collections@1.1.6");
}

// A package listed in both `dependencies` and `devDependencies`
// must appear in the resolved importer's direct-dep list exactly
// once, with `dep_type = Production` (matches pnpm: production
// wins, dev entry is silently dropped). Without dedupe the linker
// sees the same name twice and parallel step 2 races to create
// the shared `node_modules/<name>` symlink, producing EEXIST.
#[tokio::test]
async fn same_dep_in_dependencies_and_dev_dependencies_dedupes() {
    let pmap = make_packument("p-map", &["7.0.4"], "7.0.4");

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver.cache.insert("p-map".to_string(), pmap.into());

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("p-map".to_string(), "7.0.4".to_string());
    manifest
        .dev_dependencies
        .insert("p-map".to_string(), "7.0.4".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("resolve failed");

    let root = graph.importers.get(".").unwrap();
    assert_eq!(
        root.len(),
        1,
        "p-map must appear once in root deps, got {root:?}"
    );
    assert_eq!(root[0].name, "p-map");
    assert_eq!(root[0].dep_type, DepType::Production);
}

// `dependencies` also wins over `optionalDependencies` when the
// same name appears in both — same race hazard, same fix.
#[tokio::test]
async fn same_dep_in_dependencies_and_optional_dependencies_dedupes() {
    let pmap = make_packument("p-map", &["7.0.4"], "7.0.4");

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver.cache.insert("p-map".to_string(), pmap.into());

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("p-map".to_string(), "7.0.4".to_string());
    manifest
        .optional_dependencies
        .insert("p-map".to_string(), "7.0.4".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("resolve failed");

    let root = graph.importers.get(".").unwrap();
    assert_eq!(
        root.len(),
        1,
        "p-map must appear once in root deps, got {root:?}"
    );
    assert_eq!(root[0].name, "p-map");
    assert_eq!(root[0].dep_type, DepType::Production);
}

// With no `dependencies` entry, `devDependencies` wins over
// `optionalDependencies`. Covers the remaining overlap branch.
#[tokio::test]
async fn same_dep_in_dev_and_optional_dependencies_dedupes() {
    let pmap = make_packument("p-map", &["7.0.4"], "7.0.4");

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver.cache.insert("p-map".to_string(), pmap.into());

    let mut manifest = PackageJson::default();
    manifest
        .dev_dependencies
        .insert("p-map".to_string(), "7.0.4".to_string());
    manifest
        .optional_dependencies
        .insert("p-map".to_string(), "7.0.4".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("resolve failed");

    let root = graph.importers.get(".").unwrap();
    assert_eq!(
        root.len(),
        1,
        "p-map must appear once in root deps, got {root:?}"
    );
    assert_eq!(root[0].name, "p-map");
    assert_eq!(root[0].dep_type, DepType::Dev);
}

#[test]
fn pick_version_exact_pin_not_hijacked_by_dist_tag() {
    let mut packument = make_packument("foo", &["1.0.0", "1.5.0"], "1.5.0");
    packument
        .dist_tags
        .insert("1.0.0".to_string(), "1.5.0".to_string());
    let result = pick_version(
        &packument,
        "1.0.0",
        None,
        false,
        None,
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.version, "1.0.0");
}

/// Packument with a `time` map: `old` versions dated 2020, `fresh` ones
/// dated 2099 — deterministically before/after any wall-clock cutoff a
/// test-sized `minutes` value produces.
fn make_timed_packument(name: &str, old: &[&str], fresh: &[&str], latest: &str) -> Packument {
    let all: Vec<&str> = old.iter().chain(fresh.iter()).copied().collect();
    let mut packument = make_packument(name, &all, latest);
    for v in old {
        packument
            .time
            .insert(v.to_string(), "2020-01-01T00:00:00.000Z".to_string());
    }
    for v in fresh {
        packument
            .time
            .insert(v.to_string(), "2099-01-01T00:00:00.000Z".to_string());
    }
    packument
}

fn mra(minutes: u64, strict: bool, exclude: &[&str]) -> MinimumReleaseAge {
    let rules: Vec<String> = exclude.iter().map(|s| s.to_string()).collect();
    let (exclude, errors) = crate::trust::PackageVersionPolicy::parse_lossy(rules);
    assert!(errors.is_empty(), "test exclude rules must parse");
    MinimumReleaseAge {
        minutes,
        exclude,
        strict,
    }
}

#[test]
fn pick_version_for_add_steers_gated_latest_to_mature_version() {
    // The freshly published version is the one tagged `latest` — the
    // classic supply-chain scenario minimumReleaseAge exists for.
    let packument = make_timed_packument("foo", &["1.0.0"], &["1.1.0"], "1.1.0");
    let gate = mra(1440, false, &[]);
    let result = pick_version_for_add(&packument, "foo", "*", Some(&gate)).unwrap();
    assert_eq!(result.version, "1.0.0");
}

#[test]
fn pick_version_for_add_prefers_mature_latest_tag() {
    // A mature `latest` tag wins over a higher untagged fresh version,
    // matching the resolver's dist-tag preference.
    let packument = make_timed_packument("foo", &["1.0.0"], &["2.0.0"], "1.0.0");
    let gate = mra(1440, false, &[]);
    let result = pick_version_for_add(&packument, "foo", "*", Some(&gate)).unwrap();
    assert_eq!(result.version, "1.0.0");
}

#[test]
fn pick_version_for_add_lenient_fallback_admits_exact_pin() {
    // An exact pin of a fresh version has no older alternative; the
    // lenient (default) mode honors it, same as full resolution.
    let packument = make_timed_packument("foo", &["1.0.0"], &["1.1.0"], "1.1.0");
    let gate = mra(1440, false, &[]);
    let result = pick_version_for_add(&packument, "foo", "1.1.0", Some(&gate)).unwrap();
    assert_eq!(result.version, "1.1.0");
}

#[test]
fn pick_version_for_add_strict_refuses_gated_pick() {
    let packument = make_timed_packument("foo", &["1.0.0"], &["1.1.0"], "1.1.0");
    let gate = mra(1440, true, &[]);
    assert!(matches!(
        pick_version_for_add(&packument, "foo", "1.1.0", Some(&gate)),
        PickResult::AgeGated
    ));
}

#[test]
fn pick_version_for_add_exclude_exempts_registry_name() {
    let packument = make_timed_packument("foo", &["1.0.0"], &["1.1.0"], "1.1.0");
    let gate = mra(1440, false, &["foo"]);
    let result = pick_version_for_add(&packument, "foo", "*", Some(&gate)).unwrap();
    assert_eq!(result.version, "1.1.0");
}

#[test]
fn pick_version_for_add_without_gate_keeps_latest_preference() {
    let packument = make_timed_packument("foo", &["1.0.0"], &["1.1.0"], "1.1.0");
    let result = pick_version_for_add(&packument, "foo", "*", None).unwrap();
    assert_eq!(result.version, "1.1.0");
}

#[test]
fn pick_version_for_add_normalizes_gated_latest_range() {
    // `latest` passed verbatim under an active gate must be normalized at
    // the API boundary — pick_version's internal dist-tag fallback would
    // otherwise turn it into the tagged version's exact range, whose
    // lenient fallback admits the fresh publish.
    let packument = make_timed_packument("foo", &["1.0.0"], &["1.1.0"], "1.1.0");
    let gate = mra(1440, false, &[]);
    let result = pick_version_for_add(&packument, "foo", "latest", Some(&gate)).unwrap();
    assert_eq!(result.version, "1.0.0");
}

#[test]
fn pick_version_for_add_gated_latest_survives_missing_dist_tag() {
    let mut packument = make_timed_packument("foo", &["1.0.0"], &["1.1.0"], "1.1.0");
    packument.dist_tags.remove("latest");
    let gate = mra(1440, false, &[]);
    let result = pick_version_for_add(&packument, "foo", "latest", Some(&gate)).unwrap();
    assert_eq!(result.version, "1.0.0");
}

#[test]
fn pick_version_for_add_gated_latest_follows_mature_prerelease_tag() {
    let packument = make_timed_packument("cf", &["0.15.0", "1.0.0-beta.28"], &[], "1.0.0-beta.28");
    let gate = mra(1440, false, &[]);
    let result = pick_version_for_add(&packument, "cf", "latest", Some(&gate)).unwrap();
    assert_eq!(result.version, "1.0.0-beta.28");
}

#[test]
fn pick_version_for_add_gated_latest_skips_fresh_prerelease_tag() {
    let packument = make_timed_packument("cf", &["0.15.0"], &["1.0.0-beta.28"], "1.0.0-beta.28");
    let gate = mra(1440, false, &[]);
    let result = pick_version_for_add(&packument, "cf", "latest", Some(&gate)).unwrap();
    assert_eq!(result.version, "0.15.0");
}

#[test]
fn pick_version_for_add_gated_latest_excluded_package_takes_fresh_prerelease_tag() {
    let packument = make_timed_packument("cf", &["0.15.0"], &["1.0.0-beta.28"], "1.0.0-beta.28");
    let gate = mra(1440, false, &["cf"]);
    let result = pick_version_for_add(&packument, "cf", "latest", Some(&gate)).unwrap();
    assert_eq!(result.version, "1.0.0-beta.28");
}

fn assert_protocol_hijack_blocked(spec: &str) {
    let mut packument = make_packument("@victim/utils", &["1.0.0"], "1.0.0");
    packument
        .dist_tags
        .insert(spec.to_string(), "1.0.0".to_string());
    let result = pick_version(&packument, spec, None, false, None, None, false, |_, _| {
        false
    });
    assert!(
        matches!(result, super::semver_util::PickResult::NoMatch),
        "protocol-prefixed range {spec:?} reached dist-tag fallback",
    );
}

#[test]
fn cve_audit_protocol_dist_tag_hijack_blocked() {
    assert_protocol_hijack_blocked("workspace:*");
    assert_protocol_hijack_blocked("catalog:");
    assert_protocol_hijack_blocked("npm:other-pkg@1.0.0");
    assert_protocol_hijack_blocked("Workspace:*");
    assert_protocol_hijack_blocked("GIT+FILE:/local");
}

// pnpm-parity: a non-peer-declaring package between an importer and a
// peer-declaring descendant must carry the descendant's
// `(peer@version)` suffix on its own dep_path, AND on the importer
// row's `version:` field. Aube's `propagate_peer_suffixes_to_ancestors`
// post-pass closes the gap that previously only tagged the
// peer-declarer itself. Mirrors the assertion at
// `pnpm/test/monorepo/dedupePeers.test.ts:191`.
#[test]
fn peer_suffix_propagates_through_non_peer_intermediary() {
    // parent (no peers) -> leaf (peers on `peer-a`).
    let parent = mk_locked("parent", "1.0.0", &[("leaf", "1.0.0")], &[]);
    let leaf = mk_locked("leaf", "1.0.0", &[("peer-a", "1.0.0")], &[("peer-a", "^1")]);
    let peer_a = mk_locked("peer-a", "1.0.0", &[], &[]);

    let mut packages = BTreeMap::new();
    packages.insert("parent@1.0.0".to_string(), parent);
    packages.insert("leaf@1.0.0".to_string(), leaf);
    packages.insert("peer-a@1.0.0".to_string(), peer_a);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "parent".to_string(),
            dep_path: "parent@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let out = apply_peer_contexts(graph, &PeerContextOptions::default())
        .expect("test graph should converge");

    let parent_key = "parent@1.0.0(peer-a@1.0.0)";
    assert!(
        out.packages.contains_key(parent_key),
        "parent's snapshot key must propagate the descendant peer suffix; got {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
    let leaf_key = "leaf@1.0.0(peer-a@1.0.0)";
    assert!(
        out.packages.contains_key(leaf_key),
        "leaf keeps its self-peer suffix; got {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
    let importer_dep_path = &out.importers["."][0].dep_path;
    assert_eq!(
        importer_dep_path, parent_key,
        "importer DirectDep.dep_path tracks the propagated parent key"
    );
}

// Mutual peer cycle (a -> peer b, b -> peer a). The propagation post-
// pass must NOT lift `(a@…)` onto a's own dep_path — a node listing
// itself as a peer is not valid pnpm shape. The cycle break suppresses
// the package's own canonical name from cumulative additions.
#[test]
fn peer_suffix_propagation_skips_self_in_mutual_cycle() {
    let a = mk_locked("a", "1.0.0", &[("b", "1.0.0")], &[("b", "^1")]);
    let b = mk_locked("b", "1.0.0", &[("a", "1.0.0")], &[("a", "^1")]);

    let mut packages = BTreeMap::new();
    packages.insert("a@1.0.0".to_string(), a);
    packages.insert("b@1.0.0".to_string(), b);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "a".to_string(),
            dep_path: "a@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let out = apply_peer_contexts(graph, &PeerContextOptions::default())
        .expect("test graph should converge");

    // No `(a@…)` self-reference on a, no `(b@…)` self-reference on b.
    assert!(
        out.packages.contains_key("a@1.0.0(b@1.0.0)"),
        "a keeps its existing (b@…) suffix only; got {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
    assert!(
        !out.packages.contains_key("a@1.0.0(a@1.0.0)(b@1.0.0)"),
        "propagation must NOT lift a's name back onto itself"
    );
    assert!(
        out.packages.contains_key("b@1.0.0(a@1.0.0)"),
        "b keeps its existing (a@…) suffix only"
    );
    assert!(
        !out.packages.contains_key("b@1.0.0(a@1.0.0)(b@1.0.0)"),
        "propagation must NOT lift b's name back onto itself"
    );
}

// Nested self-suffix: when a package's own peer suffix already encodes
// a peer name transitively (e.g. `consumer@1(helper@1(core@1))`), the
// propagation must not double-emit `(core@…)` as a separate flat
// segment. `consumer -> helper` is an edge to its own peer, so nothing
// bubbles through it.
#[test]
fn peer_suffix_propagation_dedupes_nested_self_segments() {
    // consumer peers on helper. helper peers on core. consumer's
    // suffix nests as `(helper@1(core@1))`; we must NOT add a flat
    // `(core@1)` from the descendant scan.
    let mut consumer = mk_locked("consumer", "1.0.0", &[], &[("helper", "^1")]);
    consumer.dep_path = "consumer@1.0.0".to_string();
    let mut helper = mk_locked("helper", "1.0.0", &[("core", "1.0.0")], &[("core", "^1")]);
    helper.dep_path = "helper@1.0.0(core@1.0.0)".to_string();
    let mut core = mk_locked("core", "1.0.0", &[], &[]);
    core.dep_path = "core@1.0.0".to_string();

    let mut packages = BTreeMap::new();
    packages.insert("consumer@1.0.0".to_string(), consumer);
    packages.insert("helper@1.0.0(core@1.0.0)".to_string(), helper);
    packages.insert("core@1.0.0".to_string(), core);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "consumer".to_string(),
            dep_path: "consumer@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let out = apply_peer_contexts(graph, &PeerContextOptions::default())
        .expect("test graph should converge");

    // Consumer's nested self-suffix is preserved exactly — no flat
    // `(core@1.0.0)` is appended.
    assert!(
        out.packages
            .contains_key("consumer@1.0.0(helper@1.0.0(core@1.0.0))"),
        "consumer's nested self-suffix is preserved; got {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
    assert!(
        !out.packages
            .contains_key("consumer@1.0.0(core@1.0.0)(helper@1.0.0(core@1.0.0))"),
        "propagation must not double-emit a peer name already covered transitively in the self suffix"
    );
}

// A package that declares its own peers still picks up a peer that one
// of its real dependencies resolved from above it. pnpm 11 writes
// `@ai-sdk/react@4(react@19)(zod@4)` when `react` is its own peer and
// `zod` is only a peer of its child `@ai-sdk/mcp`.
#[test]
fn peer_suffix_propagates_descendant_peer_through_peer_declaring_parent() {
    let mut parent = mk_locked(
        "parent",
        "1.0.0",
        &[("child", "1.0.0")],
        &[("react", "^19")],
    );
    parent.dep_path = "parent@1.0.0".to_string();
    let child = mk_locked("child", "1.0.0", &[], &[("zod", "^4")]);
    let react = mk_locked("react", "19.0.0", &[], &[]);
    let zod = mk_locked("zod", "4.0.0", &[], &[]);

    let mut packages = BTreeMap::new();
    for p in [parent, child, react, zod] {
        packages.insert(p.dep_path.clone(), p);
    }

    let dep = |name: &str, dep_path: &str| DirectDep {
        name: name.to_string(),
        dep_path: dep_path.to_string(),
        dep_type: DepType::Production,
        specifier: Some("*".to_string()),
    };
    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![
            dep("parent", "parent@1.0.0"),
            dep("react", "react@19.0.0"),
            dep("zod", "zod@4.0.0"),
        ],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let out = apply_peer_contexts(graph, &PeerContextOptions::default())
        .expect("test graph should converge");

    assert!(
        out.packages
            .contains_key("parent@1.0.0(react@19.0.0)(zod@4.0.0)"),
        "parent carries its own peer and its child's resolved peer; got {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
    assert_eq!(
        out.packages["parent@1.0.0(react@19.0.0)(zod@4.0.0)"].transitive_peer_dependencies,
        vec!["zod".to_string()]
    );
}

// A package that peers on a decorated parent embeds the parent's new
// key in its own suffix, so `consumer` must not keep naming the old one.
#[test]
fn peer_suffix_propagation_updates_nested_references_to_rewritten_peers() {
    let mut consumer = mk_locked("consumer", "1.0.0", &[], &[("parent", "^1")]);
    consumer.dep_path = "consumer@1.0.0".to_string();
    let mut parent = mk_locked(
        "parent",
        "1.0.0",
        &[("child", "1.0.0")],
        &[("react", "^19")],
    );
    parent.dep_path = "parent@1.0.0".to_string();
    let child = mk_locked("child", "1.0.0", &[], &[("zod", "^4")]);
    let react = mk_locked("react", "19.0.0", &[], &[]);
    let zod = mk_locked("zod", "4.0.0", &[], &[]);

    let mut packages = BTreeMap::new();
    for p in [consumer, parent, child, react, zod] {
        packages.insert(p.dep_path.clone(), p);
    }
    let dep = |name: &str, dep_path: &str| DirectDep {
        name: name.to_string(),
        dep_path: dep_path.to_string(),
        dep_type: DepType::Production,
        specifier: Some("*".to_string()),
    };
    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![
            dep("consumer", "consumer@1.0.0"),
            dep("parent", "parent@1.0.0"),
            dep("react", "react@19.0.0"),
            dep("zod", "zod@4.0.0"),
        ],
    );
    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let out = apply_peer_contexts(graph, &PeerContextOptions::default())
        .expect("test graph should converge");

    let keys: Vec<_> = out.packages.keys().collect();
    assert!(
        keys.iter()
            .any(|k| k.starts_with("consumer@1.0.0(parent@1.0.0(react@19.0.0)(zod@4.0.0))")),
        "consumer names the rewritten parent; got {keys:?}"
    );
    assert!(
        !keys
            .iter()
            .any(|k| k.contains("(parent@1.0.0(react@19.0.0))")),
        "no key keeps the stale parent reference; got {keys:?}"
    );
}

// An ancestor that absorbs a consumer's nested peer reference must also
// follow the rewritten key, whatever the length of the old keys.
#[test]
fn peer_suffix_propagation_updates_nested_references_in_ancestors() {
    let ancestor = mk_locked("ancestor", "1.0.0", &[("consumer", "1.0.0")], &[]);
    let mut consumer = mk_locked("consumer", "1.0.0", &[], &[("parent", "^1")]);
    consumer.dep_path = "consumer@1.0.0".to_string();
    let mut parent = mk_locked(
        "parent",
        "1.0.0",
        &[("child", "1.0.0")],
        &[("react", "^19")],
    );
    parent.dep_path = "parent@1.0.0".to_string();
    let child = mk_locked("child", "1.0.0", &[], &[("zod", "^4")]);
    let react = mk_locked("react", "19.0.0", &[], &[]);
    let zod = mk_locked("zod", "4.0.0", &[], &[]);

    let mut packages = BTreeMap::new();
    for p in [ancestor, consumer, parent, child, react, zod] {
        packages.insert(p.dep_path.clone(), p);
    }
    let dep = |name: &str, dep_path: &str| DirectDep {
        name: name.to_string(),
        dep_path: dep_path.to_string(),
        dep_type: DepType::Production,
        specifier: Some("*".to_string()),
    };
    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![
            dep("ancestor", "ancestor@1.0.0"),
            dep("parent", "parent@1.0.0"),
            dep("react", "react@19.0.0"),
            dep("zod", "zod@4.0.0"),
        ],
    );
    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let out = apply_peer_contexts(graph, &PeerContextOptions::default())
        .expect("test graph should converge");

    let keys: Vec<_> = out.packages.keys().collect();
    assert!(
        keys.iter()
            .any(|k| k.starts_with("ancestor@1.0.0(parent@1.0.0(react@19.0.0)(zod@4.0.0))")),
        "ancestor names the rewritten parent; got {keys:?}"
    );
    assert!(
        !keys
            .iter()
            .any(|k| k.contains("(parent@1.0.0(react@19.0.0))")),
        "no key keeps the stale parent reference; got {keys:?}"
    );
}

// The `peersSuffixMaxLength` cap is applied after nested references are
// updated, not before.
#[test]
fn peer_suffix_length_cap_applies_to_the_final_nested_suffix() {
    let mut consumer = mk_locked("consumer", "1.0.0", &[], &[("parent", "^1")]);
    consumer.dep_path = "consumer@1.0.0".to_string();
    let mut parent = mk_locked(
        "parent",
        "1.0.0",
        &[("child", "1.0.0")],
        &[("react", "^19")],
    );
    parent.dep_path = "parent@1.0.0".to_string();
    let child = mk_locked("child", "1.0.0", &[], &[("zod", "^4")]);
    let react = mk_locked("react", "19.0.0", &[], &[]);
    let zod = mk_locked("zod", "4.0.0", &[], &[]);

    let mut packages = BTreeMap::new();
    for p in [consumer, parent, child, react, zod] {
        packages.insert(p.dep_path.clone(), p);
    }
    let dep = |name: &str, dep_path: &str| DirectDep {
        name: name.to_string(),
        dep_path: dep_path.to_string(),
        dep_type: DepType::Production,
        specifier: Some("*".to_string()),
    };
    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![
            dep("consumer", "consumer@1.0.0"),
            dep("parent", "parent@1.0.0"),
            dep("react", "react@19.0.0"),
            dep("zod", "zod@4.0.0"),
        ],
    );
    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    // The consumer's suffix fits the cap before `parent` gains `(zod@4.0.0)`
    // (28 chars) and exceeds it afterwards (39 chars).
    let options = PeerContextOptions {
        peers_suffix_max_length: 30,
        ..Default::default()
    };
    let out = apply_peer_contexts(graph, &options).expect("test graph should converge");

    let consumer_keys: Vec<_> = out
        .packages
        .keys()
        .filter(|k| k.starts_with("consumer@1.0.0"))
        .collect();
    assert_eq!(consumer_keys.len(), 1, "got {consumer_keys:?}");
    assert!(
        !consumer_keys[0].contains("parent@"),
        "consumer's over-long suffix is hashed; got {consumer_keys:?}"
    );
}

// A peer suffix must stop at the package that *supplies* the peer.
// Real-world chain: `xml2json -> node-expat -> node-gyp -> tinyglobby ->
// fdir`, where `fdir` declares an OPTIONAL `picomatch` peer and
// `tinyglobby` lists `picomatch` in its own `dependencies`. pnpm tags
// only `fdir@6.5.0(picomatch@4.0.4)`; every ancestor — including the
// supplier `tinyglobby` — stays bare. The
// `propagate_peer_suffixes_to_ancestors` post-pass used to leak
// `(picomatch@4.0.4)` all the way up to `xml2json@0.12.0`; suppressing a
// peer that the absorbing package supplies itself restores pnpm parity.
#[test]
fn peer_suffix_stops_at_supplier_of_the_peer() {
    let xml2json = mk_locked("xml2json", "0.12.0", &[("node-expat", "2.4.3")], &[]);
    let node_expat = mk_locked("node-expat", "2.4.3", &[("node-gyp", "12.3.0")], &[]);
    let node_gyp = mk_locked("node-gyp", "12.3.0", &[("tinyglobby", "0.2.17")], &[]);
    // tinyglobby supplies `picomatch` (resolving fdir's optional peer).
    let tinyglobby = mk_locked(
        "tinyglobby",
        "0.2.17",
        &[("fdir", "6.5.0"), ("picomatch", "4.0.4")],
        &[],
    );
    // fdir only *declares* the optional peer — it doesn't supply it.
    let mut fdir = mk_locked("fdir", "6.5.0", &[], &[("picomatch", "^3 || ^4")]);
    fdir.peer_dependencies_meta.insert(
        "picomatch".to_string(),
        aube_lockfile::PeerDepMeta { optional: true },
    );
    let picomatch = mk_locked("picomatch", "4.0.4", &[], &[]);

    let mut packages = BTreeMap::new();
    for p in [xml2json, node_expat, node_gyp, tinyglobby, fdir, picomatch] {
        packages.insert(p.dep_path.clone(), p);
    }

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "xml2json".to_string(),
            dep_path: "xml2json@0.12.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^0.12.0".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let out = apply_peer_contexts(graph, &PeerContextOptions::default())
        .expect("test graph should converge");

    let keys: Vec<&String> = out.packages.keys().collect();
    // Only fdir — the peer *declarer* — carries the suffix.
    assert!(
        out.packages.contains_key("fdir@6.5.0(picomatch@4.0.4)"),
        "fdir keeps its own optional-peer suffix; got {keys:?}"
    );
    // The supplier and every ancestor above it stay bare (pnpm parity).
    for bare in [
        "tinyglobby@0.2.17",
        "node-gyp@12.3.0",
        "node-expat@2.4.3",
        "xml2json@0.12.0",
    ] {
        assert!(
            out.packages.contains_key(bare),
            "{bare} must stay bare; got {keys:?}"
        );
    }
    assert!(
        !out.packages
            .contains_key("tinyglobby@0.2.17(picomatch@4.0.4)"),
        "tinyglobby supplies picomatch, so the suffix must stop there; got {keys:?}"
    );
    assert!(
        !out.packages
            .contains_key("xml2json@0.12.0(picomatch@4.0.4)"),
        "xml2json must not inherit a transitive optional peer; got {keys:?}"
    );
}

// A META-ONLY optional peer (declared in `peerDependenciesMeta` but absent
// from `peerDependencies`, exactly how `follow-redirects` declares `debug`)
// must NOT be eagerly bound from a distant ancestor's *regular* dependency.
// pnpm treats such a peer as resolvable but then collapses the binding back
// out via `dedupe-peer-dependents` whenever a peer-free path exists, so the
// realistic lockfile keeps the whole chain bare:
//   provider        (carries debug@3.2.7 as a plain dep)
//     mid_a          (bare)
//       mid_b        (bare)
//         mid_c      (bare)
//           axios    (bare)
//             fr     (bare — follow-redirects; debug stays a transitive peer)
// Binding `(debug@3.2.7)` onto that chain (as a since-reverted experiment did)
// produced suffixed variants that aube's dedupe pass — which only collapses
// *declared*-peer variants — never merged. The same subtree then hashed
// differently per install scope (whole-workspace vs single-member), splitting
// a shared global-virtual-store singleton in two and surfacing at runtime as a
// duplicate-instance "Cannot find module". This test pins the bare shape so
// the over-binding can't regress.
#[test]
fn meta_only_optional_peer_stays_bare_to_keep_singleton_shared() {
    // provider carries debug as a plain (regular) dependency.
    let provider = mk_locked(
        "provider",
        "1.0.0",
        &[("mid_a", "1.0.0"), ("debug", "3.2.7")],
        &[],
    );
    let mid_a = mk_locked("mid_a", "1.0.0", &[("mid_b", "1.0.0")], &[]);
    let mid_b = mk_locked("mid_b", "1.0.0", &[("mid_c", "1.0.0")], &[]);
    let mid_c = mk_locked("mid_c", "1.0.0", &[("axios", "1.0.0")], &[]);
    let axios = mk_locked("axios", "1.0.0", &[("fr", "1.0.0")], &[]);
    // fr = follow-redirects: debug ONLY in meta (optional), NOT in peer_deps.
    let mut fr = mk_locked("fr", "1.0.0", &[], &[]);
    fr.peer_dependencies_meta.insert(
        "debug".to_string(),
        aube_lockfile::PeerDepMeta { optional: true },
    );
    let debug = mk_locked("debug", "3.2.7", &[], &[]);

    let mut packages = BTreeMap::new();
    for p in [provider, mid_a, mid_b, mid_c, axios, fr, debug] {
        packages.insert(p.dep_path.clone(), p);
    }
    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "provider".to_string(),
            dep_path: "provider@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );
    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let out = apply_peer_contexts(graph, &PeerContextOptions::default()).expect("should converge");
    let mut keys: Vec<&String> = out.packages.keys().collect();
    keys.sort();
    // Expected: the meta-only optional `debug` peer is NOT folded into any
    // dep_path, so every node on the chain has a single bare instance and the
    // subtree hashes identically regardless of install scope.
    for bare in [
        "provider@1.0.0",
        "mid_a@1.0.0",
        "mid_b@1.0.0",
        "mid_c@1.0.0",
        "axios@1.0.0",
        "fr@1.0.0",
    ] {
        assert!(
            out.packages.contains_key(bare),
            "{bare} must exist as the single bare instance; got {keys:#?}"
        );
    }
    for suffixed in [
        "fr@1.0.0(debug@3.2.7)",
        "axios@1.0.0(debug@3.2.7)",
        "mid_c@1.0.0(debug@3.2.7)",
        "mid_b@1.0.0(debug@3.2.7)",
        "mid_a@1.0.0(debug@3.2.7)",
    ] {
        assert!(
            !out.packages.contains_key(suffixed),
            "{suffixed} must NOT be created from a meta-only optional peer; got {keys:#?}"
        );
    }
}

// ---------------------------------------------------------------------------
// direct_dep_info
// ---------------------------------------------------------------------------

fn direct_dep_info_resolver() -> Resolver {
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    Resolver::new(client)
}

fn direct_dep_info_graph(
    direct: &[(&str, &str, &str)],
    packages: &[LockedPackage],
) -> LockfileGraph {
    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        direct
            .iter()
            .map(|(name, dep_path, spec)| DirectDep {
                name: (*name).to_string(),
                dep_path: (*dep_path).to_string(),
                dep_type: DepType::Production,
                specifier: Some((*spec).to_string()),
            })
            .collect(),
    );
    let mut pkg_map = BTreeMap::new();
    for pkg in packages {
        pkg_map.insert(pkg.dep_path.clone(), pkg.clone());
    }
    LockfileGraph {
        importers,
        packages: pkg_map,
        ..Default::default()
    }
}

#[test]
fn direct_dep_info_flags_deprecated_resolved_version() {
    let mut packument = make_packument("foo", &["1.0.0", "1.0.1"], "1.0.1");
    packument.versions.get_mut("1.0.0").unwrap().deprecated = Some("use 1.0.1 instead".to_string());

    let mut resolver = direct_dep_info_resolver();
    resolver.cache.insert("foo".to_string(), packument.into());

    let pkg = mk_locked("foo", "1.0.0", &[], &[]);
    let graph = direct_dep_info_graph(&[("foo", "foo@1.0.0", "^1")], &[pkg]);

    let info = resolver.direct_dep_info(&graph);
    let entry = info.get("foo@1.0.0").expect("foo@1.0.0 should have info");
    assert!(entry.deprecated, "resolved version is deprecated");
    assert_eq!(entry.latest.as_deref(), Some("1.0.1"));
}

#[test]
fn direct_dep_info_omits_latest_when_already_on_latest() {
    let packument = make_packument("bar", &["2.0.0"], "2.0.0");
    let mut resolver = direct_dep_info_resolver();
    resolver.cache.insert("bar".to_string(), packument.into());

    let pkg = mk_locked("bar", "2.0.0", &[], &[]);
    let graph = direct_dep_info_graph(&[("bar", "bar@2.0.0", "^2")], &[pkg]);

    let info = resolver.direct_dep_info(&graph);
    // No deprecated and latest == current → no entry at all.
    assert!(
        !info.contains_key("bar@2.0.0"),
        "got unexpected entry: {info:?}"
    );
}

#[test]
fn direct_dep_info_skips_local_source_deps() {
    // file: / link: / git: deps don't have packuments and shouldn't be
    // probed for "latest" even if a same-name packument happens to be
    // cached (e.g. a transitive registry sibling). Local-source deps
    // get no badge.
    let packument = make_packument("baz", &["9.9.9"], "9.9.9");
    let mut resolver = direct_dep_info_resolver();
    resolver.cache.insert("baz".to_string(), packument.into());

    let mut pkg = mk_locked("baz", "0.0.0", &[], &[]);
    pkg.local_source = Some(LocalSource::Directory(std::path::PathBuf::from(
        "./vendor/baz",
    )));
    let graph = direct_dep_info_graph(&[("baz", "baz@0.0.0", "file:./vendor/baz")], &[pkg]);

    let info = resolver.direct_dep_info(&graph);
    assert!(
        info.is_empty(),
        "local-source dep should be skipped: {info:?}"
    );
}

#[test]
fn direct_dep_info_uses_registry_name_for_aliased_dep() {
    // `"h3-v2": "npm:h3@2.0.1-rc.20"` — the manifest alias is `h3-v2`
    // and the packument lives under the registry name `h3`. The
    // resolver's cache is keyed by registry name, so direct_dep_info
    // must follow `LockedPackage::registry_name()` (not `name`) to
    // find the packument.
    let mut packument = make_packument("h3", &["2.0.0", "2.0.1"], "2.0.1");
    packument.versions.get_mut("2.0.0").unwrap().deprecated = Some("rc only".to_string());
    let mut resolver = direct_dep_info_resolver();
    resolver.cache.insert("h3".to_string(), packument.into());

    let mut pkg = mk_locked("h3-v2", "2.0.0", &[], &[]);
    pkg.alias_of = Some("h3".to_string());
    pkg.dep_path = "h3-v2@2.0.0".to_string();
    let graph = direct_dep_info_graph(&[("h3-v2", "h3-v2@2.0.0", "npm:h3@2.0.0")], &[pkg]);

    let info = resolver.direct_dep_info(&graph);
    let entry = info
        .get("h3-v2@2.0.0")
        .expect("aliased entry should resolve via registry_name");
    assert!(entry.deprecated, "aliased resolved version is deprecated");
    assert_eq!(entry.latest.as_deref(), Some("2.0.1"));
}

#[test]
fn direct_dep_info_empty_when_no_packument_cached() {
    // Frozen-lockfile reuse: the resolver never fetches packuments, so
    // direct_dep_info should produce no entries rather than blowing up.
    let resolver = direct_dep_info_resolver();
    let pkg = mk_locked("ghost", "1.0.0", &[], &[]);
    let graph = direct_dep_info_graph(&[("ghost", "ghost@1.0.0", "^1")], &[pkg]);

    let info = resolver.direct_dep_info(&graph);
    assert!(info.is_empty(), "no packument cached → empty map");
}

#[test]
fn age_gated_updates_reports_hidden_aliased_direct_release() {
    let mut packument = make_packument("foo", &["1.0.0", "2.0.0"], "2.0.0");
    packument
        .time
        .insert("1.0.0".to_string(), "2000-01-01T00:00:00.000Z".to_string());
    packument
        .time
        .insert("2.0.0".to_string(), "2999-01-01T00:00:00.000Z".to_string());

    let mut resolver =
        direct_dep_info_resolver().with_minimum_release_age(Some(MinimumReleaseAge {
            minutes: 1440,
            ..Default::default()
        }));
    resolver.cache.insert("foo".to_string(), packument.into());

    let mut pkg = mk_locked("foo-alias", "1.0.0", &[], &[]);
    pkg.alias_of = Some("foo".to_string());
    let graph = direct_dep_info_graph(
        &[("foo-alias", "foo-alias@1.0.0", "npm:foo@latest")],
        &[pkg],
    );

    assert_eq!(
        resolver.age_gated_updates(&graph),
        vec![AgeGatedUpdate {
            name: "foo-alias".to_string(),
            version: "2.0.0".to_string(),
        }]
    );
}

#[tokio::test]
async fn optional_dep_is_skipped_while_required_dep_resolves() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0_u8; 2048];
                let _ = socket.read(&mut buf).await;
                let response =
                    "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
                socket.write_all(response.as_bytes()).await.unwrap();
            });
        }
    });

    // Pre-seed cache for the required dep so it never hits the network.
    let pmap = make_packument("p-map", &["7.0.4"], "7.0.4");
    let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
    let mut resolver = Resolver::new(client);
    resolver.cache.insert("p-map".to_string(), pmap.into());

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("p-map".to_string(), "7.0.4".to_string());
    manifest
        .optional_dependencies
        .insert("missing-optional".to_string(), "1.0.0".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("optional dep 404 must not fail the resolve");
    assert!(graph_has_package(&graph, "p-map", "7.0.4"));
    assert!(!graph_has_package(&graph, "missing-optional", "1.0.0"));
    // pnpm parity: fetch-failed optional deps leave no trace in the
    // lockfile — no skippedOptionalDependencies entry.
    assert!(
        graph
            .skipped_optional_dependencies
            .get(".")
            .is_none_or(|skipped| !skipped.contains_key("missing-optional"))
    );

    server.abort();
}

#[tokio::test]
async fn required_dep_propagates_registry_error() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0_u8; 2048];
                let _ = socket.read(&mut buf).await;
                let response =
                    "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
                socket.write_all(response.as_bytes()).await.unwrap();
            });
        }
    });

    let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
    let mut resolver = Resolver::new(client);

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("missing-required".to_string(), "1.0.0".to_string());

    let err = resolver
        .resolve(&manifest, None)
        .await
        .expect_err("required dep 404 must propagate");
    match err {
        Error::Registry(name, _) => {
            assert_eq!(name, "missing-required");
        }
        other => panic!("expected Error::Registry, got {other:?}"),
    }

    server.abort();
}

#[tokio::test]
async fn optional_dep_with_both_fetches_in_flight() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Server returns 200 for p-map and 404 for missing-optional,
    // so BOTH deps trigger real concurrent fetches.
    let pkg_body = serde_json::to_vec(&make_packument("p-map", &["7.0.4"], "7.0.4")).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let body = pkg_body.clone();
            tokio::spawn(async move {
                let mut buf = [0_u8; 2048];
                let _ = socket.read(&mut buf).await;
                let path = std::str::from_utf8(&buf)
                    .ok()
                    .and_then(|s| s.split_whitespace().nth(1))
                    .unwrap_or("/");
                if path.contains("missing-optional") {
                    let response =
                        "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
                    socket.write_all(response.as_bytes()).await.unwrap();
                } else {
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                    socket.write_all(&body).await.unwrap();
                }
            });
        }
    });

    let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
    let mut resolver = Resolver::new(client);

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("p-map".to_string(), "7.0.4".to_string());
    manifest
        .optional_dependencies
        .insert("missing-optional".to_string(), "1.0.0".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("optional dep 404 must not fail even with concurrent fetches");
    assert!(graph_has_package(&graph, "p-map", "7.0.4"));
    assert!(!graph_has_package(&graph, "missing-optional", "1.0.0"));
    // pnpm parity: fetch-failed optional deps leave no trace in the
    // lockfile — no skippedOptionalDependencies entry.
    assert!(
        graph
            .skipped_optional_dependencies
            .get(".")
            .is_none_or(|skipped| !skipped.contains_key("missing-optional"))
    );

    server.abort();
}

#[tokio::test]
async fn deferred_history_preserves_vulnerability_repicks_and_trust_failures() {
    let mut full = make_packument("demo", &["1.0.0", "2.0.0", "3.0.0"], "3.0.0");
    for v in ["1.0.0", "2.0.0", "3.0.0"] {
        full.time
            .insert(v.into(), format!("2024-0{}-01T00:00:00.000Z", &v[..1]));
    }
    full.versions
        .get_mut("2.0.0")
        .unwrap()
        .dist
        .as_mut()
        .unwrap()
        .attestations = Some(aube_registry::Attestations {
        provenance: Some(serde_json::json!({"predicateType":"https://slsa.dev/provenance/v1"})),
    });
    let mut manifest = PackageJson::default();
    manifest.dependencies.insert("demo".into(), "*".into());
    for deferred in [false, true] {
        let metadata = if deferred {
            sonic_rs::from_slice(&serde_json::to_vec(&full).unwrap()).unwrap()
        } else {
            full.clone().into()
        };
        let mut resolver = direct_dep_info_resolver()
            .with_vulnerable_ranges(BTreeMap::from([("demo".into(), vec![">=3".into()])]));
        resolver.cache.insert("demo".into(), metadata);
        let graph = resolver.resolve(&manifest, None).await.unwrap();
        assert!(graph_has_package(&graph, "demo", "2.0.0"));

        let metadata = if deferred {
            sonic_rs::from_slice(&serde_json::to_vec(&full).unwrap()).unwrap()
        } else {
            full.clone().into()
        };
        let mut resolver =
            direct_dep_info_resolver().with_dependency_policy(crate::DependencyPolicy {
                trust_policy: crate::TrustPolicy::NoDowngrade,
                ..Default::default()
            });
        resolver.cache.insert("demo".into(), metadata);
        let error = resolver.resolve(&manifest, None).await.unwrap_err();
        let Error::TrustDowngrade(details) = error else {
            panic!("unexpected error {error:?}");
        };
        assert_eq!(details.picked_version, "3.0.0");
        assert_eq!(details.prior_version, "2.0.0");
    }
}

#[test]
fn deferred_age_report_matches_complete_packument() {
    let mut full = make_packument("demo", &["1.0.0", "2.0.0"], "2.0.0");
    full.time
        .insert("1.0.0".into(), "2000-01-01T00:00:00.000Z".into());
    full.time
        .insert("2.0.0".into(), "2999-01-01T00:00:00.000Z".into());
    let pkg = mk_locked("demo", "1.0.0", &[], &[]);
    let graph = direct_dep_info_graph(&[("demo", "demo@1.0.0", "latest")], &[pkg]);
    for deferred in [false, true] {
        let metadata = if deferred {
            sonic_rs::from_slice(&serde_json::to_vec(&full).unwrap()).unwrap()
        } else {
            full.clone().into()
        };
        let mut resolver =
            direct_dep_info_resolver().with_minimum_release_age(Some(MinimumReleaseAge {
                minutes: 1440,
                ..Default::default()
            }));
        resolver.cache.insert("demo".into(), metadata);
        assert_eq!(
            resolver.age_gated_updates(&graph),
            vec![AgeGatedUpdate {
                name: "demo".into(),
                version: "2.0.0".into()
            }]
        );
    }
}

#[tokio::test]
async fn review_round12_npm_nested_override_below_direct_parent_is_kept() {
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    // npm `{"overrides": {"host": {"child": "2.0.0"}}}` applies to every
    // child below host; aube compiles it to `host>child` (direct parent only).
    let mut resolver =
        Resolver::new(client).with_overrides([("host>child".into(), "2.0.0".into())].into());
    resolver.cache.insert(
        "child".into(),
        make_packument("child", &["1.0.0", "2.0.0"], "2.0.0").into(),
    );
    let mut existing = LockfileGraph::default();
    existing.packages.insert(
        "host@1.0.0".into(),
        LockedPackage {
            name: "host".into(),
            version: "1.0.0".into(),
            dep_path: "host@1.0.0".into(),
            dependencies: [("mid".into(), "1.0.0".into())].into(),
            declared_dependencies: [("mid".into(), "1.0.0".into())].into(),
            ..Default::default()
        }
        .with_declared_dependencies_known(),
    );
    existing.packages.insert(
        "mid@1.0.0".into(),
        LockedPackage {
            name: "mid".into(),
            version: "1.0.0".into(),
            dep_path: "mid@1.0.0".into(),
            dependencies: [("child".into(), "2.0.0".into())].into(),
            declared_dependencies: [("child".into(), "^1".into())].into(),
            ..Default::default()
        }
        .with_declared_dependencies_known(),
    );
    existing.packages.insert(
        "child@2.0.0".into(),
        LockedPackage {
            name: "child".into(),
            version: "2.0.0".into(),
            dep_path: "child@2.0.0".into(),
            ..Default::default()
        },
    );
    let manifest = PackageJson {
        dependencies: [("host".into(), "1.0.0".into())].into(),
        ..Default::default()
    };
    let graph = resolver.resolve(&manifest, Some(&existing)).await.unwrap();
    assert_eq!(graph.packages["mid@1.0.0"].dependencies["child"], "2.0.0");
    assert!(!graph.packages.contains_key("child@1.0.0"));
}

/// Packuments served from the bundled primer must carry `dist.shasum`, or a
/// newly resolved Yarn Classic entry loses its `#<sha1>` fragment.
#[tokio::test]
async fn primer_backed_resolve_yields_yarn_classic_shasum_fragment() {
    let packuments: Vec<_> = primer::popular_package_names()
        .lines()
        .filter_map(|name| primer::get(name).map(|seed| (name, seed.packument())))
        .collect();
    if packuments.is_empty() {
        return;
    }
    let (name, version, shasum) = packuments
        .iter()
        .find_map(|(name, packument)| {
            let version = packument.dist_tags.get("latest")?;
            let meta = packument.versions.get(version)?;
            let leaf = meta.dependencies.is_empty()
                && meta.peer_dependencies.is_empty()
                && meta.optional_dependencies.is_empty();
            // Pick the package without regard to its shasum so a primer that
            // lost every shasum fails the assertion below instead of skipping.
            let dist = meta.dist.as_ref()?;
            leaf.then(|| (name.to_string(), version.clone(), dist.shasum.clone()))
        })
        .expect("bundled primer has no latest leaf package with dist metadata");
    let shasum = shasum.expect("primer entry lost its dist.shasum");

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "https://registry.npmjs.org/",
    ));
    let mut resolver = Resolver::new(client).with_force_metadata_primer(true);
    let mut manifest = PackageJson::default();
    manifest.dependencies.insert(name.clone(), version.clone());

    let graph = resolver.resolve(&manifest, None).await.unwrap();

    let pkg = &graph.packages[&format!("{name}@{version}")];
    assert_eq!(
        pkg.extra_meta
            .get(aube_lockfile::EXTRA_REGISTRY_SHASUM)
            .and_then(|v| v.as_str()),
        Some(shasum.as_str())
    );

    let dir = tempfile::tempdir().unwrap();
    let lockfile = dir.path().join("yarn.lock");
    aube_lockfile::yarn::write_classic(&lockfile, &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(&lockfile).unwrap();
    assert!(
        written.contains(&format!(".tgz#{shasum}\"")),
        "yarn.lock lacks the sha1 fragment:\n{written}"
    );
}

// pnpm treats a prerelease provider as its base release, so a supplied
// `react@19.0.0-rc.1` must satisfy `^19.0.0` during provider selection.
#[test]
fn apply_peer_contexts_selects_prerelease_provider_for_in_range_base() {
    let react = mk_locked("react", "19.0.0-rc.1", &[], &[]);
    // react-dom carries its own stable react, so only a prerelease-aware
    // ancestor match can pick the root's prerelease over it.
    let stable = mk_locked("react", "19.0.0", &[], &[]);
    let dom = mk_locked(
        "react-dom",
        "19.0.0",
        &[("react", "19.0.0")],
        &[("react", "^19.0.0")],
    );
    let mut packages = BTreeMap::new();
    packages.insert("react@19.0.0".to_string(), stable);
    packages.insert("react@19.0.0-rc.1".to_string(), react);
    packages.insert("react-dom@19.0.0".to_string(), dom);
    let importers = BTreeMap::from([(
        ".".to_string(),
        [("react", "19.0.0-rc.1"), ("react-dom", "19.0.0")]
            .into_iter()
            .map(|(name, version)| DirectDep {
                name: name.to_string(),
                dep_path: format!("{name}@{version}"),
                dep_type: DepType::Production,
                specifier: Some(version.to_string()),
            })
            .collect(),
    )]);
    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let out = apply_peer_contexts(graph, &PeerContextOptions::default())
        .expect("test graph should converge");
    assert!(
        out.packages
            .keys()
            .any(|k| k.starts_with("react-dom@19.0.0(react@19.0.0-rc.1)")),
        "prerelease provider should be wired as the peer: {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn lockfile_reuse_keeps_direct_dep_locked_version() {
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver.cache.insert(
        "lib".into(),
        make_packument("lib", &["1.0.0", "1.2.0"], "1.2.0").into(),
    );
    let mut holder = make_packument("holder", &["1.0.0"], "1.0.0");
    holder
        .versions
        .get_mut("1.0.0")
        .unwrap()
        .dependencies
        .insert("lib".into(), "1.0.0".into());
    resolver.cache.insert("holder".into(), holder.into());
    resolver.cache.insert(
        "extra".into(),
        make_packument("extra", &["1.0.0"], "1.0.0").into(),
    );
    let mut manifest = PackageJson::default();
    manifest.dependencies.insert("lib".into(), "^1".into());
    manifest.dependencies.insert("holder".into(), "^1".into());
    let root_lib = |graph: &LockfileGraph| -> String {
        graph.importers["."]
            .iter()
            .find(|dep| dep.name == "lib")
            .unwrap()
            .dep_path
            .clone()
    };

    let initial = resolver.resolve(&manifest, None).await.unwrap();
    assert_eq!(root_lib(&initial), "lib@1.2.0");
    assert!(initial.packages.contains_key("lib@1.0.0"));

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    aube_lockfile::pnpm::write(&path, &initial, &manifest).unwrap();
    let existing = aube_lockfile::pnpm::parse(&path).unwrap();
    manifest.dependencies.insert("extra".into(), "^1".into());
    let graph = resolver.resolve(&manifest, Some(&existing)).await.unwrap();

    // lib@1.0.0 sorts first, but the importer had 1.2.0 locked and it
    // still satisfies ^1, so an unrelated add must not move it.
    assert_eq!(root_lib(&graph), "lib@1.2.0");
    assert!(graph.packages.contains_key("lib@1.0.0"));
}

#[tokio::test]
async fn lockfile_reuse_keeps_direct_dep_locked_version_over_resolved_sibling() {
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver.cache.insert(
        "lib".into(),
        make_packument("lib", &["1.0.0", "1.2.0"], "1.2.0").into(),
    );
    let mut a = PackageJson::default();
    a.dependencies.insert("lib".into(), "1.0.0".into());
    let mut b = PackageJson::default();
    b.dependencies.insert("lib".into(), "^1.2.0".into());
    let mut manifests = vec![("a".to_string(), a), ("b".to_string(), b)];
    let workspace_packages = std::collections::HashMap::new();
    let importer_lib = |graph: &LockfileGraph, importer: &str| -> String {
        graph.importers[importer]
            .iter()
            .find(|dep| dep.name == "lib")
            .unwrap()
            .dep_path
            .clone()
    };

    let mut existing = resolver
        .resolve_workspace(&manifests, None, &workspace_packages)
        .await
        .unwrap();
    assert_eq!(importer_lib(&existing, "a"), "lib@1.0.0");
    assert_eq!(importer_lib(&existing, "b"), "lib@1.2.0");
    // Importer b locked lib@1.2.0 under `^1`, so `a`'s lib@1.0.0, which
    // resolves first and also satisfies `^1`, is a sibling dedupe candidate.
    manifests[1]
        .1
        .dependencies
        .insert("lib".into(), "^1".into());
    for dep in existing.importers.get_mut("b").unwrap() {
        if dep.name == "lib" {
            dep.specifier = Some("^1".into());
        }
    }
    let graph = resolver
        .resolve_workspace(&manifests, Some(&existing), &workspace_packages)
        .await
        .unwrap();

    assert_eq!(importer_lib(&graph, "a"), "lib@1.0.0");
    assert_eq!(importer_lib(&graph, "b"), "lib@1.2.0");
}

#[tokio::test]
async fn lockfile_reuse_finds_locked_alias_past_other_targets() {
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client.clone());
    resolver.cache.insert(
        "old-pkg".into(),
        make_packument("old-pkg", &["1.0.0"], "1.0.0").into(),
    );
    resolver.cache.insert(
        "new-pkg".into(),
        make_packument("new-pkg", &["1.2.0"], "1.2.0").into(),
    );
    let mut a = PackageJson::default();
    a.dependencies
        .insert("shim".into(), "npm:old-pkg@~1.0".into());
    let mut b = PackageJson::default();
    b.dependencies
        .insert("shim".into(), "npm:new-pkg@^1.2".into());
    // b resolves first, so sibling dedupe can't hand it a shim from a.
    let mut manifests = vec![("b".to_string(), b), ("a".to_string(), a)];
    let workspace_packages = std::collections::HashMap::new();
    let existing = resolver
        .resolve_workspace(&manifests, None, &workspace_packages)
        .await
        .unwrap();
    let mut locked_shims: Vec<_> = existing
        .packages
        .values()
        .filter(|pkg| pkg.name == "shim")
        .map(|pkg| (pkg.version.as_str(), pkg.registry_name()))
        .collect();
    locked_shims.sort();
    assert_eq!(locked_shims, [("1.0.0", "old-pkg"), ("1.2.0", "new-pkg")]);

    // Widening b's spec no longer matches the specifier saved in the
    // lockfile, which drops its own saved pick, so the lockfile search has to
    // skip a's shim@1.0.0 (old-pkg) and reuse shim@1.2.0 (new-pkg). The new
    // resolver has no packuments, so falling through to the registry fails.
    manifests[0]
        .1
        .dependencies
        .insert("shim".into(), "npm:new-pkg@^1".into());
    let mut offline = Resolver::new(client);
    let graph = offline
        .resolve_workspace(&manifests, Some(&existing), &workspace_packages)
        .await
        .unwrap();

    let b_shim = graph.importers["b"]
        .iter()
        .find(|dep| dep.name == "shim")
        .unwrap();
    let pkg = &graph.packages[&b_shim.dep_path];
    assert_eq!(pkg.registry_name(), "new-pkg");
    assert_eq!(pkg.version, "1.2.0");
}

#[tokio::test]
async fn lockfile_reuse_drops_direct_dep_lock_when_alias_target_changes() {
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver.cache.insert(
        "old-pkg".into(),
        make_packument("old-pkg", &["1.0.0"], "1.0.0").into(),
    );
    resolver.cache.insert(
        "new-pkg".into(),
        make_packument("new-pkg", &["1.0.0"], "1.0.0").into(),
    );
    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("shim".into(), "npm:old-pkg@^1".into());
    let existing = resolver.resolve(&manifest, None).await.unwrap();

    manifest
        .dependencies
        .insert("shim".into(), "npm:new-pkg@^1".into());
    let graph = resolver.resolve(&manifest, Some(&existing)).await.unwrap();

    let shim = graph
        .packages
        .values()
        .find(|pkg| pkg.name == "shim")
        .unwrap();
    assert_eq!(shim.registry_name(), "new-pkg");
}

#[tokio::test]
async fn lockfile_reuse_keeps_transitive_npm_alias() {
    // `@isaacs/cliui` depends on `string-width-cjs: npm:string-width@^4.2.0`.
    // The lockfile records that edge as just `string-width-cjs: 4.2.3`, so
    // reusing the parent has to keep the alias target for the child.
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client.clone());
    let mut cliui = make_packument("cliui", &["8.0.2"], "8.0.2");
    cliui
        .versions
        .get_mut("8.0.2")
        .unwrap()
        .dependencies
        .insert("sw-cjs".into(), "npm:sw@^4.2.0".into());
    resolver.cache.insert("cliui".into(), cliui.into());
    resolver.cache.insert(
        "sw".into(),
        make_packument("sw", &["4.2.3", "5.1.2"], "5.1.2").into(),
    );
    let mut manifest = PackageJson::default();
    manifest.dependencies.insert("cliui".into(), "^8".into());
    let mut manifests = vec![(".".to_string(), manifest)];
    let workspace_packages = std::collections::HashMap::new();
    let existing = resolver
        .resolve_workspace(&manifests, None, &workspace_packages)
        .await
        .unwrap();
    let locked = &existing.packages["sw-cjs@4.2.3"];
    assert_eq!(locked.registry_name(), "sw");

    // Adding an unrelated package re-resolves with the lockfile. Only the
    // new package's packument is available, so looking up `sw-cjs` as a
    // package of its own would fail.
    manifests[0]
        .1
        .dependencies
        .insert("other".into(), "^1".into());
    let mut offline = Resolver::new(client);
    offline.cache.insert(
        "other".into(),
        make_packument("other", &["1.0.0"], "1.0.0").into(),
    );
    let graph = offline
        .resolve_workspace(&manifests, Some(&existing), &workspace_packages)
        .await
        .unwrap();
    let pkg = &graph.packages["sw-cjs@4.2.3"];
    assert_eq!(pkg.registry_name(), "sw");
    assert_eq!(pkg.version, "4.2.3");
}

#[tokio::test]
async fn sibling_dedupe_keeps_alias_and_literal_apart() {
    // A reused alias `sw-cjs` (really `sw`) must not satisfy a literal
    // `sw-cjs` dependency added later, even though the names match.
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client.clone());
    let mut cliui = make_packument("cliui", &["8.0.2"], "8.0.2");
    cliui
        .versions
        .get_mut("8.0.2")
        .unwrap()
        .dependencies
        .insert("sw-cjs".into(), "npm:sw@^4.2.0".into());
    resolver.cache.insert("cliui".into(), cliui.into());
    resolver.cache.insert(
        "sw".into(),
        make_packument("sw", &["4.2.3", "5.1.2"], "5.1.2").into(),
    );
    let mut manifest = PackageJson::default();
    manifest.dependencies.insert("cliui".into(), "^8".into());
    let mut manifests = vec![(".".to_string(), manifest)];
    let workspace_packages = std::collections::HashMap::new();
    let existing = resolver
        .resolve_workspace(&manifests, None, &workspace_packages)
        .await
        .unwrap();

    manifests[0]
        .1
        .dependencies
        .insert("other".into(), "^1".into());
    let mut added = Resolver::new(client);
    let mut other = make_packument("other", &["1.0.0"], "1.0.0");
    other
        .versions
        .get_mut("1.0.0")
        .unwrap()
        .dependencies
        .insert("sw-cjs".into(), "^4".into());
    added.cache.insert("other".into(), other.into());
    added.cache.insert(
        "sw-cjs".into(),
        make_packument("sw-cjs", &["4.2.4"], "4.2.4").into(),
    );
    let graph = added
        .resolve_workspace(&manifests, Some(&existing), &workspace_packages)
        .await
        .unwrap();
    assert_eq!(graph.packages["sw-cjs@4.2.3"].registry_name(), "sw");
    assert_eq!(
        graph.packages["other@1.0.0"].dependencies["sw-cjs"],
        "4.2.4"
    );
    assert_eq!(graph.packages["sw-cjs@4.2.4"].registry_name(), "sw-cjs");
}

#[tokio::test]
async fn bare_override_drops_locked_transitive_alias() {
    // A bare override naming the alias, even one that equals its locked
    // version, targets the literal package. A fresh resolve does that, so
    // reusing the locked parent must not carry the alias target through.
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client.clone());
    let mut cliui = make_packument("cliui", &["8.0.2"], "8.0.2");
    cliui
        .versions
        .get_mut("8.0.2")
        .unwrap()
        .dependencies
        .insert("sw-cjs".into(), "npm:sw@^4.2.0".into());
    resolver.cache.insert("cliui".into(), cliui.clone().into());
    resolver.cache.insert(
        "sw".into(),
        make_packument("sw", &["4.2.3", "5.1.2"], "5.1.2").into(),
    );
    let mut manifest = PackageJson::default();
    manifest.dependencies.insert("cliui".into(), "^8".into());
    let existing = resolver.resolve(&manifest, None).await.unwrap();
    assert_eq!(existing.packages["sw-cjs@4.2.3"].registry_name(), "sw");

    let overrides = BTreeMap::from([("sw-cjs".to_string(), "4.2.3".to_string())]);
    let mut overridden = Resolver::new(client).with_overrides(overrides);
    overridden.cache.insert("cliui".into(), cliui.into());
    overridden.cache.insert(
        "sw-cjs".into(),
        make_packument("sw-cjs", &["4.2.3"], "4.2.3").into(),
    );
    let graph = overridden
        .resolve(&manifest, Some(&existing))
        .await
        .unwrap();
    assert_eq!(graph.packages["sw-cjs@4.2.3"].registry_name(), "sw-cjs");
}

/// A timed primer package whose kept stable releases were all published after
/// `after`, and the registry's copy of it: the same releases plus an older
/// `0.0.1` the primer left out. Every release drops its dependencies so the
/// resolve stays on this one package.
fn primer_package_with_omitted_release(after: &str) -> Option<(String, Packument)> {
    primer::popular_package_names().lines().find_map(|name| {
        let seed = primer::get(name)?;
        if !seed.has_publish_times() {
            return None;
        }
        let mut registry = seed.packument();
        let stable: Vec<&String> = registry
            .time
            .iter()
            .filter(|(version, _)| {
                node_semver::Version::parse(version.as_str())
                    .is_ok_and(|version| !version.is_prerelease())
            })
            .map(|(_, published)| published)
            .collect();
        if registry.versions.contains_key("0.0.1")
            || stable.is_empty()
            || stable.iter().any(|published| published.as_str() <= after)
        {
            return None;
        }
        let mut older = registry.versions.values().next()?.clone();
        older.version = "0.0.1".to_string();
        registry.versions.insert("0.0.1".to_string(), older);
        registry
            .time
            .insert("0.0.1".to_string(), "2000-01-01T00:00:00.000Z".to_string());
        for meta in registry.versions.values_mut() {
            meta.dependencies.clear();
            meta.optional_dependencies.clear();
            meta.peer_dependencies.clear();
            meta.peer_dependencies_meta.clear();
            meta.deprecated = None;
        }
        Some((name.to_string(), registry))
    })
}

/// Resolve the importers' `manifests` from the primer on a resolver
/// `configure` sets up. The registry serves `registry` for every request, or a
/// 404 when it is `None`. Returns the result and how many registry requests
/// the resolve made.
async fn resolve_primer_manifest(
    configure: impl FnOnce(Resolver) -> Resolver,
    manifests: &[(String, PackageJson)],
    registry: Option<&Packument>,
) -> (Result<LockfileGraph, Error>, usize) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let response: Vec<u8> = match registry {
        Some(registry) => {
            let body = serde_json::to_vec(registry).unwrap();
            let mut response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            response.extend(body);
            response
        }
        None => {
            b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_vec()
        }
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let requests = Arc::new(AtomicUsize::new(0));
    let request_count = requests.clone();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            request_count.fetch_add(1, Ordering::Relaxed);
            let response = response.clone();
            tokio::spawn(async move {
                let mut buf = [0_u8; 2048];
                let _ = socket.read(&mut buf).await;
                socket.write_all(&response).await.unwrap();
            });
        }
    });
    let cache = tempfile::tempdir().unwrap();
    let mut resolver = configure(Resolver::new(Arc::new(
        aube_registry::client::RegistryClient::new(&url),
    )))
    .with_force_metadata_primer(true)
    .with_packument_cache(cache.path().join("packuments"))
    .with_packument_full_cache(cache.path().join("packuments-full"));
    let result = resolver
        .resolve_workspace(manifests, None, &std::collections::HashMap::new())
        .await;
    server.abort();
    (result, requests.load(Ordering::Relaxed))
}

/// Resolve `name@*` from the primer, with `registry` as the registry's copy.
async fn resolve_primer_package(
    configure: impl FnOnce(Resolver) -> Resolver,
    name: &str,
    registry: &Packument,
) -> (LockfileGraph, usize) {
    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert(name.to_string(), "*".to_string());
    let (result, requests) =
        resolve_primer_manifest(configure, &[(".".to_string(), manifest)], Some(registry)).await;
    (result.unwrap(), requests)
}

/// Every release the primer keeps is newer than the cutoff, so the lenient
/// fallback would take the lowest of them. The registry has an older release
/// that clears the cutoff, so the primer's pick must not stand.
#[tokio::test]
async fn lenient_release_age_fallback_on_the_primer_checks_the_full_history() {
    let mra = MinimumReleaseAge {
        // About ten years: older than most primer releases, newer than 2000.
        minutes: 10 * 365 * 24 * 60,
        ..Default::default()
    };
    let cutoff = mra.cutoff().unwrap();
    if !primer::covers_cutoff(&cutoff) {
        return;
    }
    let Some((name, registry)) = primer_package_with_omitted_release(&cutoff) else {
        return;
    };
    let (graph, requests) = resolve_primer_package(
        |resolver| resolver.with_minimum_release_age(Some(mra)),
        &name,
        &registry,
    )
    .await;

    assert!(graph_has_package(&graph, &name, "0.0.1"), "{name}");
    assert!(requests > 0);
}

/// A lowest-version pick from the primer sees only the newest releases; the
/// registry's lowest match is older.
#[tokio::test]
async fn lowest_pick_on_the_primer_checks_the_full_history() {
    let Some((name, registry)) = primer_package_with_omitted_release("") else {
        return;
    };
    let (graph, requests) = resolve_primer_package(
        |resolver| resolver.with_resolution_mode(ResolutionMode::LowestDirect),
        &name,
        &registry,
    )
    .await;

    assert!(graph_has_package(&graph, &name, "0.0.1"), "{name}");
    assert!(requests > 0);
}

/// A timed primer package whose lowest stable release is a leaf, and that
/// release.
fn primer_lowest_leaf_release() -> Option<(String, String)> {
    primer::popular_package_names().lines().find_map(|name| {
        let seed = primer::get(name)?;
        if !seed.has_publish_times() {
            return None;
        }
        let packument = seed.packument();
        let (version, meta) = packument
            .versions
            .iter()
            .filter_map(|(version, meta)| {
                let parsed = node_semver::Version::parse(version.as_str()).ok()?;
                (!parsed.is_prerelease() && meta.deprecated.is_none()).then_some((parsed, meta))
            })
            .min_by(|(a, _), (b, _)| a.cmp(b))?;
        (meta.dependencies.is_empty()
            && meta.optional_dependencies.is_empty()
            && meta.peer_dependencies.is_empty())
        .then(|| (name.to_string(), version.to_string()))
    })
}

/// An exact version has one match, so a lowest pick from the primer needs
/// nothing older from the registry.
#[tokio::test]
async fn lowest_pick_of_an_exact_version_stays_on_the_primer() {
    let Some((name, version)) = primer_lowest_leaf_release() else {
        return;
    };
    let mut manifest = PackageJson::default();
    manifest.dependencies.insert(name.clone(), version.clone());

    let (result, requests) = resolve_primer_manifest(
        |resolver| resolver.with_resolution_mode(ResolutionMode::LowestDirect),
        &[(".".to_string(), manifest)],
        None,
    )
    .await;

    assert!(graph_has_package(&result.unwrap(), &name, &version));
    assert_eq!(requests, 0);
}

/// When the registry cannot answer, a lowest pick from the primer is still a
/// release in range, as it was before the primer could prompt a refresh.
#[tokio::test]
async fn lowest_pick_keeps_the_primer_answer_when_the_registry_fails() {
    let Some((name, version)) = primer_lowest_leaf_release() else {
        return;
    };
    let mut manifest = PackageJson::default();
    manifest.dependencies.insert(name.clone(), "*".to_string());

    let (result, requests) = resolve_primer_manifest(
        |resolver| resolver.with_resolution_mode(ResolutionMode::LowestDirect),
        &[(".".to_string(), manifest)],
        None,
    )
    .await;

    assert!(graph_has_package(&result.unwrap(), &name, &version));
    assert!(requests > 0);
}

/// An optional dependency whose primer pick needs the registry is skipped,
/// like any optional dependency the registry cannot answer for.
#[tokio::test]
async fn optional_dependency_is_skipped_when_its_history_refresh_fails() {
    let mra = MinimumReleaseAge {
        minutes: 10 * 365 * 24 * 60,
        ..Default::default()
    };
    let cutoff = mra.cutoff().unwrap();
    if !primer::covers_cutoff(&cutoff) {
        return;
    }
    let Some((name, _)) = primer_package_with_omitted_release(&cutoff) else {
        return;
    };
    let mut manifest = PackageJson::default();
    manifest
        .optional_dependencies
        .insert(name.clone(), "*".to_string());

    let (result, requests) = resolve_primer_manifest(
        |resolver| resolver.with_minimum_release_age(Some(mra)),
        &[(".".to_string(), manifest)],
        None,
    )
    .await;

    assert!(
        !result
            .unwrap()
            .packages
            .values()
            .any(|package| package.name == name)
    );
    assert!(requests > 0);
}

/// A failed history refresh leaves the primer's capped copy cached. A second
/// importer asking for the same package meets the same failure rather than
/// settling for the primer's too-new fallback.
#[tokio::test]
async fn failed_history_refresh_holds_for_every_importer() {
    let mra = MinimumReleaseAge {
        minutes: 10 * 365 * 24 * 60,
        ..Default::default()
    };
    let cutoff = mra.cutoff().unwrap();
    if !primer::covers_cutoff(&cutoff) {
        return;
    }
    let Some((name, _)) = primer_package_with_omitted_release(&cutoff) else {
        return;
    };
    let mut optional = PackageJson::default();
    optional
        .optional_dependencies
        .insert(name.clone(), "*".to_string());
    let mut required = PackageJson::default();
    required.dependencies.insert(name.clone(), "*".to_string());

    let (result, _) = resolve_primer_manifest(
        |resolver| resolver.with_minimum_release_age(Some(mra)),
        &[("a".to_string(), optional), ("b".to_string(), required)],
        None,
    )
    .await;

    assert!(
        matches!(&result, Err(Error::Registry(failed, _)) if *failed == name),
        "{name}: {:?}",
        result.map(|graph| graph.packages.keys().cloned().collect::<Vec<_>>())
    );
}
