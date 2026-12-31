# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [2.14.1](https://github.com/aubepkg/aube/compare/v2.14.0...v2.14.1) - 2026-12-31

### Fixed

- *(settings)* stop crashing on non-UTF-8 environment variables ([#2148](https://github.com/aubepkg/aube/pull/2148))
- *(resolver)* exclude @yarnpkg/libzip 3.2.2 from no-downgrade by default ([#2136](https://github.com/aubepkg/aube/pull/2136))

### Other

- vendor node-semver into aube-util and drop miette ([#2144](https://github.com/aubepkg/aube/pull/2144))
- migrate from miette to jdx-err ([#2141](https://github.com/aubepkg/aube/pull/2141))
- refresh benchmarks for v2.14.0 ([#2134](https://github.com/aubepkg/aube/pull/2134))

## [2.14.0](https://github.com/aubepkg/aube/compare/v2.13.0...v2.14.0) - 2026-12-26

### Added

- *(diff)* compare published package versions before upgrading ([#2111](https://github.com/aubepkg/aube/pull/2111))

### Fixed

- *(resolver)* exclude markdown-it 14.4.0 from no-downgrade by default ([#2109](https://github.com/aubepkg/aube/pull/2109))

### Other

- refresh benchmarks for v2.13.0 ([#2104](https://github.com/aubepkg/aube/pull/2104))

## [2.13.0](https://github.com/aubepkg/aube/compare/v2.12.1...v2.13.0) - 2026-12-20

### Added

- *(install)* add aube verify to check node_modules against committed file fingerprints ([#2100](https://github.com/aubepkg/aube/pull/2100))

### Fixed

- *(update)* keep locked releases that minimumReleaseAge would move back ([#2103](https://github.com/aubepkg/aube/pull/2103))

### Other

- refresh benchmarks for v2.12.1 ([#2101](https://github.com/aubepkg/aube/pull/2101))

## [2.12.1](https://github.com/aubepkg/aube/compare/v2.12.0...v2.12.1) - 2026-12-16

### Fixed

- *(resolver)* enforce release-age and trust policy when the primer answers ([#2083](https://github.com/aubepkg/aube/pull/2083))
- *(resolver)* stop writing metadata primer seeds to the packument cache ([#2096](https://github.com/aubepkg/aube/pull/2096))
- *(resolver)* keep the metadata primer from bypassing minimumReleaseAge ([#2090](https://github.com/aubepkg/aube/pull/2090))
- *(lockfile)* write resolution settings in v13 lockfiles by default ([#2074](https://github.com/aubepkg/aube/pull/2074))

### Other

- *(add)* run supply-chain gates alongside the install ([#2082](https://github.com/aubepkg/aube/pull/2082))
- *(resolver)* skip the primer for ranges it cannot satisfy ([#2081](https://github.com/aubepkg/aube/pull/2081))
- *(registry)* hedge registry requests that stall before responding ([#2080](https://github.com/aubepkg/aube/pull/2080))
- refresh benchmarks for v2.12.0 ([#2077](https://github.com/aubepkg/aube/pull/2077))

## [2.12.0](https://github.com/aubepkg/aube/compare/aube-resolver-v2.11.3...aube-resolver-v2.12.0) - 2026-12-14

### Fixed

- *(install)* check strict peers against a tarball's manifest version ([#2060](https://github.com/aubepkg/aube/pull/2060))
- *(resolver)* exclude chromium-bidi >=157.0.8080-0 from no-downgrade by default ([#2058](https://github.com/aubepkg/aube/pull/2058))

## [2.11.3](https://github.com/aubepkg/aube/compare/aube-resolver-v2.11.2...aube-resolver-v2.11.3) - 2026-12-03

### Fixed

- *(install)* resend stalled tarball downloads on a new connection ([#2031](https://github.com/aubepkg/aube/pull/2031))
- *(resolver)* keep npm aliases when reusing locked transitive dependencies ([#2030](https://github.com/aubepkg/aube/pull/2030))
- *(install)* only fetch git dependencies over standard transports ([#2027](https://github.com/aubepkg/aube/pull/2027))

### Other

- *(resolver)* skip revalidating primer packages on the second install ([#2023](https://github.com/aubepkg/aube/pull/2023))

## [2.11.2](https://github.com/aubepkg/aube/compare/aube-resolver-v2.11.1...aube-resolver-v2.11.2) - 2026-12-01

### Fixed

- *(resolver)* keep direct dependencies at their locked version when adding packages ([#2019](https://github.com/aubepkg/aube/pull/2019))
- *(resolver)* keep per-context optional peer bindings on lockfile reuse ([#2017](https://github.com/aubepkg/aube/pull/2017))
- *(resolver)* stamp the metadata primer from its contents so fresh clones build the same crate ([#2006](https://github.com/aubepkg/aube/pull/2006))

### Other

- *(add)* read locked packages' dependencies from local metadata instead of re-downloading ([#2015](https://github.com/aubepkg/aube/pull/2015))
- *(resolver)* settle peer suffixes for packages that embed each other through peers ([#2014](https://github.com/aubepkg/aube/pull/2014))
- refresh benchmarks for v2.11.1 ([#2005](https://github.com/aubepkg/aube/pull/2005))

## [2.11.1](https://github.com/aubepkg/aube/compare/aube-resolver-v2.11.0...aube-resolver-v2.11.1) - 2026-11-28

### Fixed

- *(resolver)* keep concurrent builds from deleting each other's primer JSON ([#1994](https://github.com/aubepkg/aube/pull/1994))

### Other

- *(resolver)* reuse peer suffix rewrites within each propagation pass ([#2001](https://github.com/aubepkg/aube/pull/2001))

## [2.11.0](https://github.com/aubepkg/aube/compare/aube-resolver-v2.10.1...aube-resolver-v2.11.0) - 2026-11-22

### Added

- *(lockfile)* write pnpm's experimental v13 lockfile ([#1979](https://github.com/aubepkg/aube/pull/1979))

### Fixed

- *(resolver)* link peerDependencies of git and remote-tarball deps ([#1983](https://github.com/aubepkg/aube/pull/1983))

## [2.10.1](https://github.com/aubepkg/aube/compare/aube-resolver-v2.10.0...aube-resolver-v2.10.1) - 2026-11-16

### Fixed

- *(update)* keep optional-peer bindings that another workspace member provides ([#1970](https://github.com/aubepkg/aube/pull/1970))
- *(resolver)* allow staged publish to trusted publisher in no-downgrade ([#1957](https://github.com/aubepkg/aube/pull/1957))
- *(resolver)* wire a registry package's peer to a workspace: provider ([#1954](https://github.com/aubepkg/aube/pull/1954))
- *(lockfile)* write pnpm settings from current config so frozen installs match ([#1953](https://github.com/aubepkg/aube/pull/1953))
- *(install)* align strict peer checks with pnpm for prereleases and rule keys ([#1940](https://github.com/aubepkg/aube/pull/1940))
- *(resolver)* keep locked optional peer bindings on unrelated adds ([#1941](https://github.com/aubepkg/aube/pull/1941))
- *(resolver)* exclude Vercel CLI dependencies from no-downgrade ([#1933](https://github.com/aubepkg/aube/pull/1933))

## [2.10.0](https://github.com/aubepkg/aube/compare/aube-resolver-v2.9.0...aube-resolver-v2.10.0) - 2026-11-09

### Fixed

- *(resolver)* resolve gated latest to a mature prerelease dist-tag ([#1928](https://github.com/aubepkg/aube/pull/1928))
- *(resolver)* drop unused optional peers during lockfile reuse ([#1920](https://github.com/aubepkg/aube/pull/1920))
- *(resolver)* exclude vercel >=58.5.1 from no-downgrade by default ([#1910](https://github.com/aubepkg/aube/pull/1910))
- *(lockfile)* stop writing gitHosted on git and GitHub Packages resolutions ([#1904](https://github.com/aubepkg/aube/pull/1904))

## [2.9.0](https://github.com/aubepkg/aube/compare/aube-resolver-v2.8.5...aube-resolver-v2.9.0) - 2026-11-01

### Fixed

- *(resolver)* read npm staged-publish approver from _npmUser, require provenance ([#1899](https://github.com/aubepkg/aube/pull/1899))
- *(resolver)* carry dist.shasum through the metadata primer ([#1892](https://github.com/aubepkg/aube/pull/1892))
- *(lockfile)* keep yarn classic #sha1 fragments on update and new entries ([#1886](https://github.com/aubepkg/aube/pull/1886))

## [2.8.4](https://github.com/aubepkg/aube/compare/aube-resolver-v2.8.3...aube-resolver-v2.8.4) - 2026-10-27

### Fixed

- *(lockfile)* keep existing npm lock entries intact on unrelated adds ([#1851](https://github.com/aubepkg/aube/pull/1851))
- *(lockfile)* keep pnpm settings and local tarball metadata on rewrite ([#1857](https://github.com/aubepkg/aube/pull/1857))
- *(resolver)* match pnpm peer suffixes for peer-cycle providers ([#1859](https://github.com/aubepkg/aube/pull/1859))
- *(lockfile)* keep npm local dependency specs of linked packages ([#1855](https://github.com/aubepkg/aube/pull/1855))
- *(lockfile)* write deprecated and unscoped string bin on npm lock entries ([#1858](https://github.com/aubepkg/aube/pull/1858))
- *(resolver)* keep required peers of locked packages on re-resolve ([#1863](https://github.com/aubepkg/aube/pull/1863))
- *(resolver)* match pnpm peer suffixes for aliased and out-of-range optional peers ([#1849](https://github.com/aubepkg/aube/pull/1849))
- *(resolver)* omit a package's own peers from its transitivePeerDependencies ([#1860](https://github.com/aubepkg/aube/pull/1860))
- *(resolver)* resolve absolute local children of tarball dependencies ([#1852](https://github.com/aubepkg/aube/pull/1852))
- *(resolver)* write hasInstallScript on new npm lockfile entries ([#1846](https://github.com/aubepkg/aube/pull/1846))

## [2.8.2](https://github.com/aubepkg/aube/compare/aube-resolver-v2.8.1...aube-resolver-v2.8.2) - 2026-10-22

### Fixed

- *(resolver)* keep catalog: specifier when a ranged override targets a catalog ([#1816](https://github.com/aubepkg/aube/pull/1816))
- *(lockfile)* carry descendant peers through peer-declaring packages like pnpm 11 ([#1805](https://github.com/aubepkg/aube/pull/1805))

## [2.8.1](https://github.com/aubepkg/aube/compare/aube-resolver-v2.8.0...aube-resolver-v2.8.1) - 2026-10-20

### Fixed

- *(lockfile)* omit unreferenced catalog entries from pnpm-lock.yaml ([#1788](https://github.com/aubepkg/aube/pull/1788))
- *(lockfile)* resolve optional peers like pnpm 11 ([#1793](https://github.com/aubepkg/aube/pull/1793))
- *(resolver)* honor minimumReleaseAge in update and dedupe on npmjs.org ([#1791](https://github.com/aubepkg/aube/pull/1791))
- *(lockfile)* sort peer suffix by full name@version like pnpm ([#1792](https://github.com/aubepkg/aube/pull/1792))
- *(lockfile)* keep npm optional flags and re-resolve file: peers on add ([#1775](https://github.com/aubepkg/aube/pull/1775))

## [2.7.1](https://github.com/aubepkg/aube/compare/aube-resolver-v2.7.0...aube-resolver-v2.7.1) - 2026-10-15

### Fixed

- *(lockfile)* keep resolved peers out of bun.lock dependencies ([#1727](https://github.com/aubepkg/aube/pull/1727))
- *(resolver)* apply link: overrides to workspace members like pnpm ([#1729](https://github.com/aubepkg/aube/pull/1729))

## [2.7.0](https://github.com/aubepkg/aube/compare/aube-resolver-v2.6.1...aube-resolver-v2.7.0) - 2026-10-07

### Fixed

- *(install)* link workspace peers of file: dependencies ([#1679](https://github.com/aubepkg/aube/pull/1679))

### Other

- refresh benchmarks for v2.6.1 ([#1675](https://github.com/aubepkg/aube/pull/1675))

## [2.6.1](https://github.com/aubepkg/aube/compare/aube-resolver-v2.6.0...aube-resolver-v2.6.1) - 2026-09-29

### Fixed

- *(resolver)* converge peer-context pass on dense hashed peer webs ([#1669](https://github.com/aubepkg/aube/pull/1669))

### Other

- refresh benchmarks for v2.6.0 ([#1667](https://github.com/aubepkg/aube/pull/1667))

## [2.6.0](https://github.com/aubepkg/aube/compare/aube-resolver-v2.5.1...aube-resolver-v2.6.0) - 2026-09-28

### Added

- publish an agent skill with release packslips ([#1644](https://github.com/aubepkg/aube/pull/1644))
- support Bun 1.4 scoped overrides in bun.lock and package.json ([#1639](https://github.com/aubepkg/aube/pull/1639))

### Fixed

- *(trust)* allow why-is-node-running 3.2.2 without provenance ([#1653](https://github.com/aubepkg/aube/pull/1653))
- *(import)* read Bun 1.4 lockfiles and link peer dependencies when importing ([#1638](https://github.com/aubepkg/aube/pull/1638))

## [2.5.1](https://github.com/aubepkg/aube/compare/aube-resolver-v2.5.0...aube-resolver-v2.5.1) - 2026-09-27

### Other

- refresh benchmarks for v2.5.0 ([#1630](https://github.com/aubepkg/aube/pull/1630))

## [2.5.0](https://github.com/aubepkg/aube/compare/aube-resolver-v2.4.0...aube-resolver-v2.5.0) - 2026-09-26

### Fixed

- *(resolver)* show paste-ready exemptions in trust downgrade errors ([#1609](https://github.com/aubepkg/aube/pull/1609))

### Other

- *(resolver)* reuse full metadata for exact optional dependencies ([#1622](https://github.com/aubepkg/aube/pull/1622))
- *(resolver)* decode fetched release metadata on demand ([#1620](https://github.com/aubepkg/aube/pull/1620))
- *(resolver)* decode cached release metadata on demand ([#1619](https://github.com/aubepkg/aube/pull/1619))
- *(resolver)* separate version selection from dependency metadata ([#1618](https://github.com/aubepkg/aube/pull/1618))
- refresh benchmarks for v2.4.0 ([#1608](https://github.com/aubepkg/aube/pull/1608))
- refresh benchmarks for v2.4.0 ([#1595](https://github.com/aubepkg/aube/pull/1595))

## [2.4.0](https://github.com/aubepkg/aube/compare/aube-resolver-v2.3.0...aube-resolver-v2.4.0) - 2026-09-25

### Fixed

- *(resolver)* exclude webpack-dev-middleware@7.4.6 from no-downgrade by default ([#1592](https://github.com/aubepkg/aube/pull/1592))

### Other

- refresh benchmarks for v2.3.0 ([#1593](https://github.com/aubepkg/aube/pull/1593))
- send bug reports to GitHub Issues ([#1583](https://github.com/aubepkg/aube/pull/1583))

## [2.2.16](https://github.com/aubepkg/aube/compare/v2.2.15...v2.2.16) - 2026-09-13

### Fixed

- *(add)* install local tarballs by manifest name ([#1532](https://github.com/aubepkg/aube/pull/1532))

## [2.2.15](https://github.com/aubepkg/aube/compare/aube-resolver-v2.2.14...aube-resolver-v2.2.15) - 2026-09-12

### Other

- update Cargo.toml dependencies

## [2.2.13](https://github.com/aubepkg/aube/compare/aube-resolver-v2.2.12...aube-resolver-v2.2.13) - 2026-09-09

### Other

- improve guides, references, and site design ([#1503](https://github.com/aubepkg/aube/pull/1503))

## [2.2.5](https://github.com/aubepkg/aube/compare/aube-resolver-v2.2.4...aube-resolver-v2.2.5) - 2026-09-03

### Other

- move routine workflows to GitHub-hosted runners ([#1469](https://github.com/aubepkg/aube/pull/1469))
- move project to aubepkg and aube.sh ([#1460](https://github.com/aubepkg/aube/pull/1460))
- refresh benchmarks for v2.2.4 ([#1434](https://github.com/aubepkg/aube/pull/1434))

## [2.2.4](https://github.com/jdx/aube/compare/aube-resolver-v2.2.3...aube-resolver-v2.2.4) - 2026-08-31

### Other

- refresh benchmarks for v2.2.3 ([#1417](https://github.com/jdx/aube/pull/1417))

## [2.2.1](https://github.com/jdx/aube/compare/aube-resolver-v2.2.0...aube-resolver-v2.2.1) - 2026-08-29

### Fixed

- *(resolver)* match pnpm importer peer semantics ([#1399](https://github.com/jdx/aube/pull/1399))

### Other

- *(install)* validate trustPolicy from compact trust histories ([#1403](https://github.com/jdx/aube/pull/1403))
- refresh benchmarks for v2.2.0 ([#1384](https://github.com/jdx/aube/pull/1384))
- *(sponsors)* replace 37signals with omacom foundation ([#1380](https://github.com/jdx/aube/pull/1380))

## [2.2.0](https://github.com/jdx/aube/compare/aube-resolver-v2.1.0...aube-resolver-v2.2.0) - 2026-08-25

### Other

- refresh benchmarks for v2.1.0 ([#1372](https://github.com/jdx/aube/pull/1372))

## [2.1.0](https://github.com/jdx/aube/compare/aube-resolver-v2.0.1...aube-resolver-v2.1.0) - 2026-08-23

### Other

- *(resolver)* bypass network limit for primer metadata ([#1353](https://github.com/jdx/aube/pull/1353))
- *(resolver)* bypass network limit for disk metadata ([#1352](https://github.com/jdx/aube/pull/1352))
- refresh benchmarks for v2.0.1 ([#1350](https://github.com/jdx/aube/pull/1350))

## [1.41.0](https://github.com/jdx/aube/compare/aube-resolver-v1.40.0...aube-resolver-v1.41.0) - 2026-08-16

### Fixed

- *(resolver)* avoid lowest-direct API break ([#1311](https://github.com/jdx/aube/pull/1311))
- *(sbom)* filter unsupported optional packages ([#1309](https://github.com/jdx/aube/pull/1309))
- *(resolver)* separate lowest-direct resolution ([#1307](https://github.com/jdx/aube/pull/1307))
- *(install)* enable embedded memory diagnostics ([#1303](https://github.com/jdx/aube/pull/1303))
- *(resolver)* skip optional peers in auto-install hoist pass ([#1291](https://github.com/jdx/aube/pull/1291))

### Other

- refresh benchmarks for v1.40.0 ([#1290](https://github.com/jdx/aube/pull/1290))

## [1.40.0](https://github.com/jdx/aube/compare/aube-resolver-v1.39.0...aube-resolver-v1.40.0) - 2026-08-13

### Other

- refresh benchmarks for v1.39.0 ([#1285](https://github.com/jdx/aube/pull/1285))
- Update Star History chart links with sealed tokens

## [1.39.0](https://github.com/jdx/aube/compare/aube-resolver-v1.38.1...aube-resolver-v1.39.0) - 2026-08-12

### Other

- refresh benchmarks for v1.38.1 ([#1257](https://github.com/jdx/aube/pull/1257))

## [1.38.1](https://github.com/jdx/aube/compare/aube-resolver-v1.38.0...aube-resolver-v1.38.1) - 2026-08-10

### Fixed

- *(resolver)* preserve dependency type for auto-installed peers ([#1252](https://github.com/jdx/aube/pull/1252))

### Other

- refresh benchmarks for v1.38.0 ([#1244](https://github.com/jdx/aube/pull/1244))

## [1.38.0](https://github.com/jdx/aube/compare/aube-resolver-v1.37.0...aube-resolver-v1.38.0) - 2026-08-07

### Other

- refresh benchmarks for v1.37.0 ([#1211](https://github.com/jdx/aube/pull/1211))
- refresh benchmarks for v1.37.0 ([#1206](https://github.com/jdx/aube/pull/1206))

## [1.37.0](https://github.com/jdx/aube/compare/aube-resolver-v1.36.0...aube-resolver-v1.37.0) - 2026-07-31

### Added

- *(scripts)* use pnpm trusted dependency list ([#1199](https://github.com/jdx/aube/pull/1199))

### Fixed

- *(update)* warn when release age hides upgrades ([#1193](https://github.com/jdx/aube/pull/1193))

### Other

- refresh benchmarks for v1.36.0 ([#1185](https://github.com/jdx/aube/pull/1185))

## [1.36.0](https://github.com/jdx/aube/compare/aube-resolver-v1.35.0...aube-resolver-v1.36.0) - 2026-07-29

### Fixed

- *(resolver)* use local root version for peer context ([#1179](https://github.com/jdx/aube/pull/1179))

### Other

- refresh benchmarks for v1.35.0 ([#1172](https://github.com/jdx/aube/pull/1172))

## [1.35.0](https://github.com/jdx/aube/compare/aube-resolver-v1.34.0...aube-resolver-v1.35.0) - 2026-07-28

### Added

- *(add)* block new and lookalike package names ([#1157](https://github.com/jdx/aube/pull/1157))
- *(trust)* add package publishing checks ([#1144](https://github.com/jdx/aube/pull/1144))

### Other

- refresh benchmarks for v1.34.0 ([#1124](https://github.com/jdx/aube/pull/1124))

## [1.34.0](https://github.com/jdx/aube/compare/aube-resolver-v1.33.1...aube-resolver-v1.34.0) - 2026-07-27

### Fixed

- *(resolver)* never prefer a deprecated version inside a range ([#1136](https://github.com/jdx/aube/pull/1136))

## [1.33.1](https://github.com/jdx/aube/compare/aube-resolver-v1.33.0...aube-resolver-v1.33.1) - 2026-07-25

### Fixed

- *(resolver)* make versioned entries in the trust-exclude defaults work ([#1118](https://github.com/jdx/aube/pull/1118))
- *(resolver)* exclude @hono/node-server from no-downgrade by default ([#1113](https://github.com/jdx/aube/pull/1113))

## [1.33.0](https://github.com/jdx/aube/compare/aube-resolver-v1.32.0...aube-resolver-v1.33.0) - 2026-07-25

### Fixed

- *(resolver)* explain trust downgrade failures ([#1110](https://github.com/jdx/aube/pull/1110))
- *(resolver)* exclude @octokit/endpoint from no-downgrade by default ([#1088](https://github.com/jdx/aube/pull/1088))

### Other

- refresh benchmarks for v1.32.0 ([#1080](https://github.com/jdx/aube/pull/1080))

## [1.32.0](https://github.com/jdx/aube/compare/aube-resolver-v1.31.0...aube-resolver-v1.32.0) - 2026-07-22

### Other

- refresh benchmarks for v1.31.0 ([#1072](https://github.com/jdx/aube/pull/1072))

## [1.30.0](https://github.com/jdx/aube/compare/aube-resolver-v1.29.1...aube-resolver-v1.30.0) - 2026-07-20

### Other

- refresh benchmarks for v1.29.1 ([#1060](https://github.com/jdx/aube/pull/1060))

## [1.29.1](https://github.com/jdx/aube/compare/aube-resolver-v1.29.0...aube-resolver-v1.29.1) - 2026-07-16

### Fixed

- *(add)* honor minimumReleaseAge when pinning manifest versions ([#1056](https://github.com/jdx/aube/pull/1056))

## [1.29.0](https://github.com/jdx/aube/compare/aube-resolver-v1.28.0...aube-resolver-v1.29.0) - 2026-07-16

### Other

- refresh benchmarks for v1.28.0 ([#1050](https://github.com/jdx/aube/pull/1050))

## [1.28.0](https://github.com/jdx/aube/compare/aube-resolver-v1.27.0...aube-resolver-v1.28.0) - 2026-07-16

### Fixed

- *(resolver)* handle versionless scoped npm aliases ([#1044](https://github.com/jdx/aube/pull/1044))

### Other

- refresh benchmarks for v1.27.0 ([#1041](https://github.com/jdx/aube/pull/1041))
- undo 7-day soak toolchain changes ([#1039](https://github.com/jdx/aube/pull/1039))

## [1.27.0](https://github.com/jdx/aube/compare/aube-resolver-v1.26.0...aube-resolver-v1.27.0) - 2026-07-13

### Other

- 7-day soak across toolchain and deps, cold-path hints, pinned tooling ([#1020](https://github.com/jdx/aube/pull/1020))
- refresh benchmarks for v1.26.0 ([#1002](https://github.com/jdx/aube/pull/1002))

## [1.26.0](https://github.com/jdx/aube/compare/aube-resolver-v1.25.2...aube-resolver-v1.26.0) - 2026-07-06

### Added

- *(resolver)* allow trust exclude version ranges ([#989](https://github.com/jdx/aube/pull/989))

### Fixed

- *(resolver)* derive integrity from dist.shasum when dist.integrity is absent ([#994](https://github.com/jdx/aube/pull/994))

### Other

- Update sponsor references for jdx.dev ([#978](https://github.com/jdx/aube/pull/978))
- refresh benchmarks for v1.25.2 ([#975](https://github.com/jdx/aube/pull/975))

## [1.25.2](https://github.com/jdx/aube/compare/aube-resolver-v1.25.1...aube-resolver-v1.25.2) - 2026-07-01

### Fixed

- *(resolver)* allow git deps without package manifests ([#970](https://github.com/jdx/aube/pull/970))

### Other

- refresh benchmarks for v1.25.1 ([#962](https://github.com/jdx/aube/pull/962))
- *(deps)* update rust crate criterion to 0.8 ([#955](https://github.com/jdx/aube/pull/955))

## [1.25.1](https://github.com/jdx/aube/compare/aube-resolver-v1.25.0...aube-resolver-v1.25.1) - 2026-06-25

### Other

- *(resolver)* share ancestor chains via Arc instead of per-dep deep clone ([#949](https://github.com/jdx/aube/pull/949))
- refresh benchmarks for v1.25.0 ([#947](https://github.com/jdx/aube/pull/947))

## [1.25.0](https://github.com/jdx/aube/compare/aube-resolver-v1.24.0...aube-resolver-v1.25.0) - 2026-06-25

### Added

- *(runtime)* add shell-activated tool shims ([#945](https://github.com/jdx/aube/pull/945))
- *(resolver)* support globs and version unions in minimumReleaseAgeExclude ([#941](https://github.com/jdx/aube/pull/941))

### Other

- *(resolver)* index existing-lockfile scans by name ([#930](https://github.com/jdx/aube/pull/930))
- refresh benchmarks for v1.24.0 ([#937](https://github.com/jdx/aube/pull/937))

## [1.24.0](https://github.com/jdx/aube/compare/aube-resolver-v1.23.0...aube-resolver-v1.24.0) - 2026-06-23

### Fixed

- *(install)* validate trust policy on lockfile reuse ([#929](https://github.com/jdx/aube/pull/929))

### Other

- refresh benchmarks for v1.23.0 ([#922](https://github.com/jdx/aube/pull/922))

## [1.23.0](https://github.com/jdx/aube/compare/aube-resolver-v1.22.0...aube-resolver-v1.23.0) - 2026-06-21

### Other

- refresh benchmarks for v1.22.0 ([#907](https://github.com/jdx/aube/pull/907))

## [1.22.0](https://github.com/jdx/aube/compare/aube-resolver-v1.21.0...aube-resolver-v1.22.0) - 2026-06-17

### Fixed

- *(embedder)* honor the embedder profile in the install banner and cache/name sites ([#888](https://github.com/jdx/aube/pull/888))
- *(install)* close pnpm-lock.yaml parity and re-resolution gaps ([#896](https://github.com/jdx/aube/pull/896))
- *(lockfile)* close pnpm-lock.yaml formatting and field parity gaps ([#893](https://github.com/jdx/aube/pull/893))
- *(install)* repair member installs under sharedWorkspaceLockfile=false ([#891](https://github.com/jdx/aube/pull/891))
- *(lockfile)* only write time: under resolution-mode=time-based ([#892](https://github.com/jdx/aube/pull/892))

### Other

- refresh benchmarks for v1.21.0 ([#890](https://github.com/jdx/aube/pull/890))

## [1.21.0](https://github.com/jdx/aube/compare/aube-resolver-v1.20.0...aube-resolver-v1.21.0) - 2026-06-13

### Added

- *(lockfile)* emit packageExtensionsChecksum and pnpmfileChecksum for pnpm parity ([#883](https://github.com/jdx/aube/pull/883))

### Fixed

- *(install)* map peer-suffixed source deps to their canonical store index ([#885](https://github.com/jdx/aube/pull/885))
- *(packaging)* restore endevco npm scope ([#887](https://github.com/jdx/aube/pull/887))

## [1.20.0](https://github.com/jdx/aube/compare/aube-resolver-v1.19.0...aube-resolver-v1.20.0) - 2026-06-13

### Added

- *(pnpmfile)* run readPackage on importer manifests (full pnpm parity) ([#881](https://github.com/jdx/aube/pull/881))

### Other

- link to all sponsors ([#876](https://github.com/jdx/aube/pull/876))
- refresh benchmarks for v1.19.0 ([#866](https://github.com/jdx/aube/pull/866))

## [1.19.0](https://github.com/jdx/aube/compare/aube-resolver-v1.18.2...aube-resolver-v1.19.0) - 2026-06-11

### Added

- *(runtime)* node version switching and aube self-version management ([#861](https://github.com/jdx/aube/pull/861))

### Other

- refresh benchmarks for v1.18.2 ([#851](https://github.com/jdx/aube/pull/851))

## [1.18.2](https://github.com/jdx/aube/compare/aube-resolver-v1.18.1...aube-resolver-v1.18.2) - 2026-06-08

### Other

- migrate project links to jdx ([#845](https://github.com/jdx/aube/pull/845))

## [1.18.1](https://github.com/jdx/aube/compare/aube-resolver-v1.18.0...aube-resolver-v1.18.1) - 2026-06-07

### Other

- refresh benchmarks for v1.18.0 ([#841](https://github.com/jdx/aube/pull/841))

## [1.18.0](https://github.com/jdx/aube/compare/aube-resolver-v1.17.1...aube-resolver-v1.18.0) - 2026-06-04

### Added

- add sponsors command ([#824](https://github.com/jdx/aube/pull/824))

### Fixed

- *(resolver)* preserve remote tarball integrity ([#825](https://github.com/jdx/aube/pull/825))

### Other

- refresh benchmarks for v1.17.1 ([#820](https://github.com/jdx/aube/pull/820))

## [1.17.1](https://github.com/jdx/aube/compare/aube-resolver-v1.17.0...aube-resolver-v1.17.1) - 2026-05-31

### Other

- *(ci)* switch back to namespace runners ([#819](https://github.com/jdx/aube/pull/819))

## [1.17.0](https://github.com/jdx/aube/compare/aube-resolver-v1.16.1...aube-resolver-v1.17.0) - 2026-05-31

### Added

- *(resolver)* trust staged publishes ([#810](https://github.com/jdx/aube/pull/810))

### Other

- *(resolver)* cover alias peer cycle ([#813](https://github.com/jdx/aube/pull/813))
- *(ci)* switch to github-hosted runners ([#814](https://github.com/jdx/aube/pull/814))
- refresh benchmarks for v1.16.1 ([#808](https://github.com/jdx/aube/pull/808))

## [1.16.1](https://github.com/jdx/aube/compare/aube-resolver-v1.16.0...aube-resolver-v1.16.1) - 2026-05-29

### Other

- refresh benchmarks for v1.16.0 ([#787](https://github.com/jdx/aube/pull/787))

## [1.16.0](https://github.com/jdx/aube/compare/aube-resolver-v1.15.0...aube-resolver-v1.16.0) - 2026-05-25

### Added

- *(pnpm)* catch up with pnpm 11 parity ([#761](https://github.com/jdx/aube/pull/761))

### Fixed

- *(resolver)* pin hosted git tarball integrity ([#783](https://github.com/jdx/aube/pull/783))
- *(resolver)* skip fast fail for optional deps ([#756](https://github.com/jdx/aube/pull/756))

### Other

- refresh benchmarks for v1.15.0 ([#750](https://github.com/jdx/aube/pull/750))
- *(resolver)* hoist BFS state into ResolveDriver, split process_task ([#745](https://github.com/jdx/aube/pull/745))
- *(resolver)* split resolve.rs into submodules ([#738](https://github.com/jdx/aube/pull/738))

## [1.15.0](https://github.com/jdx/aube/compare/aube-resolver-v1.14.1...aube-resolver-v1.15.0) - 2026-05-17

### Added

- *(yarn)* support berry portal and exec protocols ([#729](https://github.com/jdx/aube/pull/729))

### Fixed

- *(yarn)* support esm exec generators ([#736](https://github.com/jdx/aube/pull/736))

### Other

- refresh benchmarks for v1.14.1 ([#721](https://github.com/jdx/aube/pull/721))

## [1.14.0](https://github.com/jdx/aube/compare/aube-resolver-v1.13.1...aube-resolver-v1.14.0) - 2026-05-14

### Other

- refresh benchmarks for v1.13.1 ([#687](https://github.com/jdx/aube/pull/687))

## [1.13.0](https://github.com/jdx/aube/compare/aube-resolver-v1.12.0...aube-resolver-v1.13.0) - 2026-05-13

### Fixed

- *(install)* skip prerelease dist-tag latest in postinstall summary ([#668](https://github.com/jdx/aube/pull/668))

### Other

- *(resolver)* correct build.rs version_cap comment to match measured numbers ([#676](https://github.com/jdx/aube/pull/676))
- *(resolver)* drop primer version_cap from 1000 to 100 ([#674](https://github.com/jdx/aube/pull/674))
- *(resolver)* shrink primer by dropping deterministic tarball URLs and shasum ([#664](https://github.com/jdx/aube/pull/664))
- refresh benchmarks for v1.12.0 ([#625](https://github.com/jdx/aube/pull/625))

## [1.12.0](https://github.com/jdx/aube/compare/aube-resolver-v1.11.0...aube-resolver-v1.12.0) - 2026-05-12

### Fixed

- *(update)* preserve cross-platform optionals and time entries ([#637](https://github.com/jdx/aube/pull/637))

### Other

- *(resolver)* pre-size name_index + trim CLAUDE.md perf wishlists ([#638](https://github.com/jdx/aube/pull/638))
- refresh benchmarks for v1.11.0 ([#622](https://github.com/jdx/aube/pull/622))

## [1.11.0](https://github.com/jdx/aube/compare/aube-resolver-v1.10.4...aube-resolver-v1.11.0) - 2026-05-11

### Added

- *(install)* fill resolving bar against a real denominator ([#611](https://github.com/jdx/aube/pull/611))

### Other

- refresh benchmarks for v1.10.4 ([#600](https://github.com/jdx/aube/pull/600))

## [1.10.1](https://github.com/jdx/aube/compare/aube-resolver-v1.10.0...aube-resolver-v1.10.1) - 2026-05-10

### Other

- refresh benchmarks for v1.10.0 ([#571](https://github.com/jdx/aube/pull/571))
- *(registry)* swap simd-json for sonic-rs on packument hot path ([#569](https://github.com/jdx/aube/pull/569))
- refresh benchmarks for v1.10.0 ([#566](https://github.com/jdx/aube/pull/566))

## [1.10.0](https://github.com/jdx/aube/compare/aube-resolver-v1.9.1...aube-resolver-v1.10.0) - 2026-05-10

### Added

- *(resolver)* propagate peer suffix through non-peer-declaring ancestors ([#563](https://github.com/jdx/aube/pull/563))
- *(diag)* instrument install and add aube diag subcommand ([#547](https://github.com/jdx/aube/pull/547))

### Other

- refresh benchmarks for v1.9.1 ([#555](https://github.com/jdx/aube/pull/555))
- lead hero with auto-install promise over speed ([#557](https://github.com/jdx/aube/pull/557))
- *(install)* adaptive limiter + tarball http1 split ([#548](https://github.com/jdx/aube/pull/548))
- refresh benchmarks for v1.9.1 ([#534](https://github.com/jdx/aube/pull/534))
- refresh benchmarks for v1.9.0 ([#532](https://github.com/jdx/aube/pull/532))

## [1.9.1](https://github.com/jdx/aube/compare/aube-resolver-v1.9.0...aube-resolver-v1.9.1) - 2026-05-06

### Fixed

- *(resolver)* fetch registry on primer range miss ([#531](https://github.com/jdx/aube/pull/531))
- *(ci)* harden primer generation ([#528](https://github.com/jdx/aube/pull/528))

### Other

- refresh benchmarks for v1.9.0 ([#525](https://github.com/jdx/aube/pull/525))
- cold install pipeline overhaul ([#522](https://github.com/jdx/aube/pull/522))

## [1.9.0](https://github.com/jdx/aube/compare/aube-resolver-v1.8.0...aube-resolver-v1.9.0) - 2026-05-05

### Other

- refresh benchmarks for v1.8.0 ([#508](https://github.com/jdx/aube/pull/508))

## [1.8.0](https://github.com/jdx/aube/compare/aube-resolver-v1.7.0...aube-resolver-v1.8.0) - 2026-05-03

### Added

- *(progress)* redesign install progress UI ([#501](https://github.com/jdx/aube/pull/501))
- *(run)* prefer local bins for run and dlx ([#502](https://github.com/jdx/aube/pull/502))
- *(codes)* introduce ERR_AUBE_/WARN_AUBE_ codes, exit codes, dep chains ([#492](https://github.com/jdx/aube/pull/492))

### Fixed

- *(resolver)* prefer closest ancestor for unmet peers over distant matches ([#503](https://github.com/jdx/aube/pull/503))
- *(release)* embed primer in linux tarballs ([#493](https://github.com/jdx/aube/pull/493))
- *(lockfile)* honor bun workspace-scoped direct deps ([#489](https://github.com/jdx/aube/pull/489))

### Other

- refresh benchmarks for v1.7.0 ([#490](https://github.com/jdx/aube/pull/490))

## [1.7.0](https://github.com/jdx/aube/compare/aube-resolver-v1.6.2...aube-resolver-v1.7.0) - 2026-05-03

### Fixed

- *(resolver)* resolve nested link:/file: deps from local parents and overrides ([#470](https://github.com/jdx/aube/pull/470))

### Other

- refresh benchmarks for v1.6.2 ([#474](https://github.com/jdx/aube/pull/474))
- refresh benchmarks for v1.6.2 ([#467](https://github.com/jdx/aube/pull/467))

## [1.6.2](https://github.com/jdx/aube/compare/aube-resolver-v1.6.1...aube-resolver-v1.6.2) - 2026-05-01

### Added

- *(cli)* check engines.{aube,pnpm} and workspace per-project engines ([#458](https://github.com/jdx/aube/pull/458))

## [1.6.1](https://github.com/jdx/aube/compare/aube-resolver-v1.6.0...aube-resolver-v1.6.1) - 2026-05-01

### Fixed

- *(ci)* unblock v1.6.0 release publishing path ([#460](https://github.com/jdx/aube/pull/460))

### Other

- refresh benchmarks for v1.5.2 ([#459](https://github.com/jdx/aube/pull/459))

## [1.6.0](https://github.com/jdx/aube/compare/aube-resolver-v1.5.2...aube-resolver-v1.6.0) - 2026-05-01

### Other

- cache hot-path work across install, resolver, and registry ([#453](https://github.com/jdx/aube/pull/453))
- refresh benchmarks for v1.5.2 ([#452](https://github.com/jdx/aube/pull/452))
- refresh benchmarks for v1.5.2 ([#448](https://github.com/jdx/aube/pull/448))

## [1.5.2](https://github.com/jdx/aube/compare/aube-resolver-v1.5.1...aube-resolver-v1.5.2) - 2026-04-30

### Fixed

- *(resolver)* detect host libc via /proc/self/maps ([#398](https://github.com/jdx/aube/pull/398))
- *(install)* fetch hosted git deps over https, not ssh ([#394](https://github.com/jdx/aube/pull/394))

### Other

- *(resolver)* add bundled metadata primer ([#397](https://github.com/jdx/aube/pull/397))
- thank Namespace for GitHub Actions runner support ([#412](https://github.com/jdx/aube/pull/412))
- *(resolver)* fetch full metadata for age-gated resolves ([#391](https://github.com/jdx/aube/pull/391))
- refresh benchmarks for v1.5.1 ([#392](https://github.com/jdx/aube/pull/392))

## [1.5.0](https://github.com/jdx/aube/compare/aube-resolver-v1.4.0...aube-resolver-v1.5.0) - 2026-04-29

### Fixed

- *(resolver)* require structured trust evidence ([#379](https://github.com/jdx/aube/pull/379))
- *(resolver)* bound resolved package stream ([#377](https://github.com/jdx/aube/pull/377))

## [1.4.0](https://github.com/jdx/aube/compare/aube-resolver-v1.3.0...aube-resolver-v1.4.0) - 2026-04-28

### Added

- *(audit)* support update fix mode ([#363](https://github.com/jdx/aube/pull/363))

### Fixed

- *(resolver)* trust benchmark fixture churn packages ([#370](https://github.com/jdx/aube/pull/370))
- roundup of critical/high audit findings ([#361](https://github.com/jdx/aube/pull/361))
- *(resolver)* exclude provenance churn packages ([#360](https://github.com/jdx/aube/pull/360))
- *(packaging)* include README on published aube crate ([#349](https://github.com/jdx/aube/pull/349))

### Other

- warn about npm install caveats ([#368](https://github.com/jdx/aube/pull/368))

## [1.3.0](https://github.com/jdx/aube/compare/aube-resolver-v1.2.1...aube-resolver-v1.3.0) - 2026-04-27

### Added

- *(security)* enforce trustPolicy by default, add paranoid bundle, security docs ([#333](https://github.com/jdx/aube/pull/333))

### Fixed

- *(resolver)* accept abbreviated git commit SHAs in user specs ([#346](https://github.com/jdx/aube/pull/346))
- *(lockfile)* preserve npm platform optional metadata ([#329](https://github.com/jdx/aube/pull/329))
- bun.lock parity for workspaces, platforms, and locked versions ([#327](https://github.com/jdx/aube/pull/327))

## [1.2.1](https://github.com/jdx/aube/compare/aube-resolver-v1.2.0...aube-resolver-v1.2.1) - 2026-04-26

### Fixed

- *(install)* keep transitive peers out of root modules ([#316](https://github.com/jdx/aube/pull/316))
- pnpm snapshot round-trip + workspace negation patterns ([#312](https://github.com/jdx/aube/pull/312))

### Other

- *(resolver)* avoid full packuments for aged metadata ([#314](https://github.com/jdx/aube/pull/314))

## [1.2.0](https://github.com/jdx/aube/compare/aube-resolver-v1.1.0...aube-resolver-v1.2.0) - 2026-04-25

### Fixed

- lockfile and resolver correctness pass ([#291](https://github.com/jdx/aube/pull/291))

### Security

- cve-class hardening across linker, registry, resolver, install ([#296](https://github.com/jdx/aube/pull/296))

## [1.1.0](https://github.com/jdx/aube/compare/aube-resolver-v1.0.0...aube-resolver-v1.1.0) - 2026-04-24

### Added

- *(resolver)* support pnpm `&path:/<sub>` git dep selector ([#273](https://github.com/jdx/aube/pull/273))

### Fixed

- *(resolver)* wire transitive url/git subdeps into parent snapshot ([#276](https://github.com/jdx/aube/pull/276))

### Other

- *(bun)* preserve top-level + per-entry metadata on roundtrip ([#250](https://github.com/jdx/aube/pull/250))
- dedup pass + registry/store perf wave ([#254](https://github.com/jdx/aube/pull/254))
- shared helpers + migrate hardcoded sites ([#245](https://github.com/jdx/aube/pull/245))

## [1.0.0](https://github.com/jdx/aube/compare/aube-resolver-v1.0.0-beta.12...aube-resolver-v1.0.0) - 2026-04-23

### Other

- split lib.rs into focused modules ([#235](https://github.com/jdx/aube/pull/235))

## [1.0.0-beta.12](https://github.com/jdx/aube/compare/aube-resolver-v1.0.0-beta.11...aube-resolver-v1.0.0-beta.12) - 2026-04-22

### Other

- cross-crate dedup pass ([#208](https://github.com/jdx/aube/pull/208))
- enrich NoMatch error with importer, chain, available versions ([#205](https://github.com/jdx/aube/pull/205))
- treat empty version range as `*` ([#206](https://github.com/jdx/aube/pull/206))
- allow exotic subdeps from local parents ([#201](https://github.com/jdx/aube/pull/201))
- cross-crate correctness and security fixes ([#196](https://github.com/jdx/aube/pull/196))

## [1.0.0-beta.11](https://github.com/jdx/aube/compare/aube-resolver-v1.0.0-beta.10...aube-resolver-v1.0.0-beta.11) - 2026-04-21

### Other

- warm-install speedup ([#177](https://github.com/jdx/aube/pull/177))

## [1.0.0-beta.10](https://github.com/jdx/aube/compare/aube-resolver-v1.0.0-beta.9...aube-resolver-v1.0.0-beta.10) - 2026-04-21

### Fixed

- pnpm-workspace.yaml overrides/patches, npm: alias overrides, cross-platform pnpm-lock ([#175](https://github.com/jdx/aube/pull/175))

### Other

- avoid sorting packument versions during picks ([#176](https://github.com/jdx/aube/pull/176))
- scope deprecation warnings + add `aube deprecations` ([#170](https://github.com/jdx/aube/pull/170))
- collapse install bool bags into enums, FxHashMap in resolver ([#165](https://github.com/jdx/aube/pull/165))

## [1.0.0-beta.9](https://github.com/jdx/aube/compare/aube-resolver-v1.0.0-beta.8...aube-resolver-v1.0.0-beta.9) - 2026-04-20

### Other

- silence peer-dep mismatches by default (bun parity) ([#158](https://github.com/jdx/aube/pull/158))

## [1.0.0-beta.7](https://github.com/jdx/aube/compare/aube-resolver-v1.0.0-beta.6...aube-resolver-v1.0.0-beta.7) - 2026-04-19

### Other

- pnpm compat: multi-document lockfile + override over npm-alias ([#116](https://github.com/jdx/aube/pull/116))
- link bare-semver deps to workspace packages (yarn/npm/bun style) ([#118](https://github.com/jdx/aube/pull/118))
- byte-identical pnpm-lock.yaml / bun.lock on re-emit ([#107](https://github.com/jdx/aube/pull/107))
- classify bare http(s) URLs as tarballs ([#114](https://github.com/jdx/aube/pull/114))

## [1.0.0-beta.6](https://github.com/jdx/aube/compare/aube-resolver-v1.0.0-beta.5...aube-resolver-v1.0.0-beta.6) - 2026-04-19

### Other

- dedupe root deps declared in multiple sections ([#102](https://github.com/jdx/aube/pull/102))
- widen aube-lock.yaml to every common platform ([#94](https://github.com/jdx/aube/pull/94))
- honor pnpm overrides "-" removal marker ([#98](https://github.com/jdx/aube/pull/98))
- extract peer-context pass into its own module ([#91](https://github.com/jdx/aube/pull/91))
- resolve catalog: indirection on override targets ([#78](https://github.com/jdx/aube/pull/78))

## [1.0.0-beta.3](https://github.com/jdx/aube/compare/aube-resolver-v1.0.0-beta.2...aube-resolver-v1.0.0-beta.3) - 2026-04-19

### Added

- *(cli)* support jsr: specifier protocol ([#19](https://github.com/jdx/aube/pull/19))

### Other

- discover from workspace root + package.json sources ([#44](https://github.com/jdx/aube/pull/44))
- preserve npm-alias as folder name on fresh resolve ([#37](https://github.com/jdx/aube/pull/37))
- *(npm)* resolve peer deps when installing from package-lock.json ([#35](https://github.com/jdx/aube/pull/35))
- *(npm)* support npm:<real>@<ver> aliases + fix dep_path tail ([#30](https://github.com/jdx/aube/pull/30))
- Parse pnpm snapshot optional dependencies ([#18](https://github.com/jdx/aube/pull/18))

## [1.0.0-beta.2](https://github.com/jdx/aube/compare/aube-resolver-v1.0.0-beta.1...aube-resolver-v1.0.0-beta.2) - 2026-04-18

### Other

- aube-cli crate -> aube ([#7](https://github.com/jdx/aube/pull/7))
