# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [2.15.0](https://github.com/aubepkg/aube/compare/v2.14.0...v2.15.0) - 2027-01-02

### Added

- Report package reuse and cached installs to a CLX host ([#2158](https://github.com/aubepkg/aube/pull/2158))
- Report package progress to a parent clx display ([#2156](https://github.com/aubepkg/aube/pull/2156))

### Fixed

- Keep explicit non-optional peers in package-lock.json ([#2162](https://github.com/aubepkg/aube/pull/2162))
- Run the package's binary in shell mode ([#2147](https://github.com/aubepkg/aube/pull/2147))
- Stop crashing on non-UTF-8 environment variables ([#2148](https://github.com/aubepkg/aube/pull/2148))
- Pick the first alias when binaries share a target ([#2140](https://github.com/aubepkg/aube/pull/2140))
- Exclude @yarnpkg/libzip 3.2.2 from no-downgrade by default ([#2136](https://github.com/aubepkg/aube/pull/2136))

## [2.14.0](https://github.com/aubepkg/aube/compare/v2.13.0...v2.14.0) - 2026-12-26

### Added

- *(diff)* compare published package versions before upgrading ([#2111](https://github.com/aubepkg/aube/pull/2111))

### Fixed

- *(settings)* honor --config.color and --config.loglevel ([#2116](https://github.com/aubepkg/aube/pull/2116))
- *(settings)* honor workspace YAML in settings read at startup ([#2115](https://github.com/aubepkg/aube/pull/2115))
- *(settings)* honor catalogMode and other pnpm settings from workspace YAML ([#2114](https://github.com/aubepkg/aube/pull/2114))
- keep stderr under --silent in aube node and pinned aube versions ([#2118](https://github.com/aubepkg/aube/pull/2118))
- *(add)* honor savePrefix from workspace YAML ([#2113](https://github.com/aubepkg/aube/pull/2113))

### Other

- *(linker)* speed up warm macOS installs without the global virtual store ([#2110](https://github.com/aubepkg/aube/pull/2110))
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

- *(resolver)* stop writing metadata primer seeds to the packument cache ([#2096](https://github.com/aubepkg/aube/pull/2096))
- *(store)* open shared lock files readable so installs work on NFS ([#2095](https://github.com/aubepkg/aube/pull/2095))
- *(resolver)* keep the metadata primer from bypassing minimumReleaseAge ([#2090](https://github.com/aubepkg/aube/pull/2090))
- *(lockfile)* scope no-save lockfile updates to the selected project ([#2079](https://github.com/aubepkg/aube/pull/2079))
- *(lockfile)* write resolution settings in v13 lockfiles by default ([#2074](https://github.com/aubepkg/aube/pull/2074))

### Other

- *(registry)* read the system CA store once per command, not per client ([#2084](https://github.com/aubepkg/aube/pull/2084))
- *(add)* run supply-chain gates alongside the install ([#2082](https://github.com/aubepkg/aube/pull/2082))
- *(install)* send OSV bloom hits at once and re-ask slow queries ([#2087](https://github.com/aubepkg/aube/pull/2087))
- *(remove)* prune shared workspace lockfiles instead of re-resolving ([#2086](https://github.com/aubepkg/aube/pull/2086))
- *(remove)* skip the whole-store check before relinking a pruned lockfile ([#2085](https://github.com/aubepkg/aube/pull/2085))
- *(registry)* hedge registry requests that stall before responding ([#2080](https://github.com/aubepkg/aube/pull/2080))
- refresh benchmarks for v2.12.0 ([#2077](https://github.com/aubepkg/aube/pull/2077))
- *(install)* check OSV advisories while resolving on clean installs ([#2075](https://github.com/aubepkg/aube/pull/2075))

## [2.12.0](https://github.com/aubepkg/aube/compare/v2.11.3...v2.12.0) - 2026-12-14

### Added

- *(embed)* let a host give one install its own environment ([#2069](https://github.com/aubepkg/aube/pull/2069))

### Fixed

- *(install)* record workspace siblings as link: in member lockfiles ([#2064](https://github.com/aubepkg/aube/pull/2064))
- *(install)* keep link: dependencies in npm lockfiles so frozen installs pass ([#2063](https://github.com/aubepkg/aube/pull/2063))
- *(list)* include dependency paths in --json and list the current workspace member ([#2059](https://github.com/aubepkg/aube/pull/2059))
- *(install)* record member lockfile file: and link: paths relative to the member ([#2062](https://github.com/aubepkg/aube/pull/2062))
- *(install)* read member lockfiles when sharedWorkspaceLockfile=false ([#2061](https://github.com/aubepkg/aube/pull/2061))
- *(init)* accept --scope so `npm init --scope` works through the npm shim ([#2053](https://github.com/aubepkg/aube/pull/2053))

### Other

- *(add)* check new packages against OSV while they link, and wait at most 1s more ([#2068](https://github.com/aubepkg/aube/pull/2068))

## [2.11.3](https://github.com/aubepkg/aube/compare/v2.11.2...v2.11.3) - 2026-12-03

### Fixed

- *(install)* resend stalled tarball downloads on a new connection ([#2031](https://github.com/aubepkg/aube/pull/2031))
- *(add)* stop add -g re-adds from removing other global packages ([#2025](https://github.com/aubepkg/aube/pull/2025))

### Other

- *(install)* cap tarball downloads at 128 and reuse their connections ([#2037](https://github.com/aubepkg/aube/pull/2037))
- *(add)* skip the second OSV query for packages the name gate already cleared ([#2034](https://github.com/aubepkg/aube/pull/2034))
- *(add)* check new package names against OSV while their packuments download ([#2033](https://github.com/aubepkg/aube/pull/2033))
- *(install)* overlap the live OSV advisory check with fetching tarballs ([#2032](https://github.com/aubepkg/aube/pull/2032))
- *(add)* check only newly added package versions against OSV ([#2022](https://github.com/aubepkg/aube/pull/2022))

## [2.11.2](https://github.com/aubepkg/aube/compare/v2.11.1...v2.11.2) - 2026-12-01

### Fixed

- *(store)* sweep stream tempfiles abandoned by interrupted installs ([#2018](https://github.com/aubepkg/aube/pull/2018))

### Other

- *(install)* map cached packuments, skip re-hashing unchanged ones and prefetch the OSV bloom ([#2016](https://github.com/aubepkg/aube/pull/2016))
- *(resolver)* settle peer suffixes for packages that embed each other through peers ([#2014](https://github.com/aubepkg/aube/pull/2014))
- *(deps)* raise MSRV to Rust 1.97 and update yamlpath/yamlpatch to 1.33 ([#2012](https://github.com/aubepkg/aube/pull/2012))
- *(install)* avoid linking new packages twice on warm installs ([#2010](https://github.com/aubepkg/aube/pull/2010))
- *(install)* parallelize streamed store-index verification ([#2009](https://github.com/aubepkg/aube/pull/2009))
- refresh benchmarks for v2.11.1 ([#2005](https://github.com/aubepkg/aube/pull/2005))

## [2.11.1](https://github.com/aubepkg/aube/compare/v2.11.0...v2.11.1) - 2026-11-28

### Fixed

- *(publish)* key scoped tarball attachment by unsanitized name ([#1990](https://github.com/aubepkg/aube/pull/1990))

### Other

- *(install)* read only the manifest fields install needs ([#2002](https://github.com/aubepkg/aube/pull/2002))
- *(install)* reuse the lockfile graph and its virtual store hashes ([#1999](https://github.com/aubepkg/aube/pull/1999))
- *(gvs)* reuse shared entries without indexes and trim the link phase ([#1998](https://github.com/aubepkg/aube/pull/1998))
- *(install)* overlap the install's bookkeeping with its other work ([#1997](https://github.com/aubepkg/aube/pull/1997))

## [2.11.0](https://github.com/aubepkg/aube/compare/v2.10.1...v2.11.0) - 2026-11-22

### Added

- *(lockfile)* write pnpm's experimental v13 lockfile ([#1979](https://github.com/aubepkg/aube/pull/1979))
- *(lockfile)* read pnpm's experimental v13 lockfile ([#1977](https://github.com/aubepkg/aube/pull/1977))

### Fixed

- *(linker)* resolve Windows .cmd bin shims relative to their own folder ([#1986](https://github.com/aubepkg/aube/pull/1986))
- *(install)* run prepare for git-hosted tarball deps ([#1984](https://github.com/aubepkg/aube/pull/1984))

## [2.10.1](https://github.com/aubepkg/aube/compare/v2.10.0...v2.10.1) - 2026-11-16

### Fixed

- *(update)* re-resolve a named transitive dep within its parent's range ([#1976](https://github.com/aubepkg/aube/pull/1976))
- *(install)* refetch a tarball whose stream body breaks mid-download ([#1974](https://github.com/aubepkg/aube/pull/1974))
- *(audit)* look up npm-aliased dependencies under their registry name ([#1971](https://github.com/aubepkg/aube/pull/1971))
- *(update)* keep optional-peer bindings that another workspace member provides ([#1970](https://github.com/aubepkg/aube/pull/1970))
- *(sbom)* include packages that only workspace members depend on ([#1967](https://github.com/aubepkg/aube/pull/1967))
- *(audit)* keep --fix=update advisories while a workspace member still reaches the vulnerable version ([#1968](https://github.com/aubepkg/aube/pull/1968))
- *(resolver)* wire a registry package's peer to a workspace: provider ([#1954](https://github.com/aubepkg/aube/pull/1954))
- *(lockfile)* write pnpm settings from current config so frozen installs match ([#1953](https://github.com/aubepkg/aube/pull/1953))
- *(remove)* reconcile shared-lockfile workspace removals through the workspace install ([#1952](https://github.com/aubepkg/aube/pull/1952))
- *(exec)* run commands from PATH when no project bin provides them ([#1950](https://github.com/aubepkg/aube/pull/1950))
- *(install)* align strict peer checks with pnpm for prereleases and rule keys ([#1940](https://github.com/aubepkg/aube/pull/1940))
- *(exec)* keep activated tool shims on PATH for exec, dlx and run <bin> ([#1935](https://github.com/aubepkg/aube/pull/1935))

## [2.10.0](https://github.com/aubepkg/aube/compare/v2.9.0...v2.10.0) - 2026-11-09

### Added

- *(workspace)* add --no-include-workspace-root and use it for npm --workspaces ([#1917](https://github.com/aubepkg/aube/pull/1917))

### Fixed

- *(audit)* audit every workspace importer, not just the root ([#1927](https://github.com/aubepkg/aube/pull/1927))
- *(shim)* map npm --workspace/--workspaces to --filter/-r on script commands ([#1916](https://github.com/aubepkg/aube/pull/1916))
- *(install)* drop npm --audit/--fund flags in the npm shim ([#1908](https://github.com/aubepkg/aube/pull/1908))

## [2.9.0](https://github.com/aubepkg/aube/compare/v2.8.5...v2.9.0) - 2026-11-01

### Added

- *(embed)* let hosts verify package provenance before fetch ([#1900](https://github.com/aubepkg/aube/pull/1900))

### Fixed

- *(install)* write packageManager to fresh .modules.yaml ([#1902](https://github.com/aubepkg/aube/pull/1902))
- *(resolver)* read npm staged-publish approver from _npmUser, require provenance ([#1899](https://github.com/aubepkg/aube/pull/1899))

## [2.8.5](https://github.com/aubepkg/aube/compare/v2.8.4...v2.8.5) - 2026-10-30

### Other

- *(deps)* bump taiki-e/install-action from 2.87.28 to 2.87.29 ([#1872](https://github.com/aubepkg/aube/pull/1872))

## [2.8.4](https://github.com/aubepkg/aube/compare/v2.8.3...v2.8.4) - 2026-10-27

### Fixed

- *(install)* link the bins of a dependency's link: deps into its .bin ([#1873](https://github.com/aubepkg/aube/pull/1873))
- *(install)* keep workspace and native lockfiles usable with --lockfile-dir ([#1856](https://github.com/aubepkg/aube/pull/1856))
- *(install)* relink bins when a link: or workspace dep's bin changes ([#1839](https://github.com/aubepkg/aube/pull/1839))
- *(lockfile)* keep npm local dependency specs of linked packages ([#1855](https://github.com/aubepkg/aube/pull/1855))
- *(lockfile)* keep bun member peer providers on clean frozen install ([#1847](https://github.com/aubepkg/aube/pull/1847))
- *(linker)* link peers satisfied by file: dependencies to the directory aube creates ([#1850](https://github.com/aubepkg/aube/pull/1850))
- *(run)* add workspace root bins to member script PATH ([#1845](https://github.com/aubepkg/aube/pull/1845))

## [2.8.2](https://github.com/aubepkg/aube/compare/v2.8.1...v2.8.2) - 2026-10-22

### Fixed

- *(resolver)* keep catalog: specifier when a ranged override targets a catalog ([#1816](https://github.com/aubepkg/aube/pull/1816))
- *(install)* preserve colliding registry aliases in frozen installs ([#1812](https://github.com/aubepkg/aube/pull/1812))
- *(outdated)* stop blaming prerelease latest on minimumReleaseAge ([#1807](https://github.com/aubepkg/aube/pull/1807))

## [2.8.1](https://github.com/aubepkg/aube/compare/v2.8.0...v2.8.1) - 2026-10-20

### Fixed

- *(lockfile)* omit unreferenced catalog entries from pnpm-lock.yaml ([#1788](https://github.com/aubepkg/aube/pull/1788))
- *(install)* treat an empty CI env var as not CI ([#1786](https://github.com/aubepkg/aube/pull/1786))
- *(workspace)* install a non-member subdirectory on its own ([#1787](https://github.com/aubepkg/aube/pull/1787))
- *(install)* make --force re-materialize linked packages ([#1789](https://github.com/aubepkg/aube/pull/1789))
- *(npm)* translate min release age ([#1770](https://github.com/aubepkg/aube/pull/1770))

## [2.8.0](https://github.com/aubepkg/aube/compare/v2.7.2...v2.8.0) - 2026-10-19

### Added

- *(install)* add useDefaultTrustedDependencies to opt out of the built-in trust list ([#1767](https://github.com/aubepkg/aube/pull/1767))

### Fixed

- *(install)* strip default shim dir from PATH when AUBE_SHIM_DIR is unset ([#1761](https://github.com/aubepkg/aube/pull/1761))

## [2.7.2](https://github.com/aubepkg/aube/compare/v2.7.1...v2.7.2) - 2026-10-17

### Fixed

- *(deps)* bump zip to 9 ([#1756](https://github.com/aubepkg/aube/pull/1756))
- *(workspace)* let --filter select the root project by name ([#1754](https://github.com/aubepkg/aube/pull/1754))

## [2.7.1](https://github.com/aubepkg/aube/compare/v2.7.0...v2.7.1) - 2026-10-15

### Fixed

- *(pack)* honor files negations and dir/** patterns ([#1752](https://github.com/aubepkg/aube/pull/1752))
- *(add)* treat -C/--dir/--prefix as the exact project directory ([#1751](https://github.com/aubepkg/aube/pull/1751))
- *(install)* link a symlinked member's deps from its real location ([#1748](https://github.com/aubepkg/aube/pull/1748))
- *(install)* record the bins aube links so cleanup removes only those ([#1734](https://github.com/aubepkg/aube/pull/1734))
- *(lockfile)* keep bun.lock lockfileVersion when re-resolving outside install ([#1732](https://github.com/aubepkg/aube/pull/1732))
- *(install)* remove stale symlinked bins of link: and workspace deps ([#1731](https://github.com/aubepkg/aube/pull/1731))
- *(install)* map npm's --legacy-peer-deps instead of treating it as a package ([#1730](https://github.com/aubepkg/aube/pull/1730))
- *(install)* show the member directory for workspace deps in aube ll ([#1725](https://github.com/aubepkg/aube/pull/1725))
- *(install)* show a workspace dep's version in the install summary ([#1724](https://github.com/aubepkg/aube/pull/1724))
- *(lockfile)* accept file: deps of npm workspace members when frozen ([#1714](https://github.com/aubepkg/aube/pull/1714))

## [2.7.0](https://github.com/aubepkg/aube/compare/v2.6.1...v2.7.0) - 2026-10-07

### Added

- *(update)* show project name in interactive picker title ([#1702](https://github.com/aubepkg/aube/pull/1702))

### Fixed

- *(lockfile)* report the real version of file: and link: deps ([#1645](https://github.com/aubepkg/aube/pull/1645))
- *(dlx)* resolve relative file: specs from the invoking directory ([#1708](https://github.com/aubepkg/aube/pull/1708))
- *(install)* keep local deps installable from a relocated lockfile ([#1703](https://github.com/aubepkg/aube/pull/1703))
- *(dlx)* accept Windows paths in file: package specs ([#1642](https://github.com/aubepkg/aube/pull/1642))
- *(install)* keep the warm path when dedupe-direct-deps skips a member link ([#1688](https://github.com/aubepkg/aube/pull/1688))
- *(install)* link the bins of link: dependencies ([#1684](https://github.com/aubepkg/aube/pull/1684))
- *(lockfile)* read and write workspace members' link: deps relative to the member ([#1680](https://github.com/aubepkg/aube/pull/1680))
- *(registry)* expose transport causes and validate CA files ([#1681](https://github.com/aubepkg/aube/pull/1681))
- *(install)* link workspace peers of file: dependencies ([#1679](https://github.com/aubepkg/aube/pull/1679))
- *(install)* remove stale .bin shims for dependencies dropped from the graph ([#1673](https://github.com/aubepkg/aube/pull/1673))

### Other

- *(deps)* bump sigstore crates to 0.14 and adapt provenance signing ([#1706](https://github.com/aubepkg/aube/pull/1706))
- *(deps)* bump sigstore crates and adapt provenance digest to 0.13 ([#1705](https://github.com/aubepkg/aube/pull/1705))
- *(run)* guard synchronized incremental script picker redraws ([#1682](https://github.com/aubepkg/aube/pull/1682))
- run clippy on Windows and fix the warnings only it finds ([#1640](https://github.com/aubepkg/aube/pull/1640))
- refresh benchmarks for v2.6.1 ([#1675](https://github.com/aubepkg/aube/pull/1675))

## [2.6.1](https://github.com/aubepkg/aube/compare/v2.6.0...v2.6.1) - 2026-09-29

### Fixed

- *(install)* reuse linked trees when the lockfile and store are deleted ([#1671](https://github.com/aubepkg/aube/pull/1671))

### Other

- *(deps)* bump usage-rs to 6.12.0 and adapt to FlagMeta::effect() ([#1668](https://github.com/aubepkg/aube/pull/1668))
- *(install)* verify each store entry once across dep_paths ([#1659](https://github.com/aubepkg/aube/pull/1659))
- refresh benchmarks for v2.6.0 ([#1667](https://github.com/aubepkg/aube/pull/1667))

## [2.6.0](https://github.com/aubepkg/aube/compare/v2.5.1...v2.6.0) - 2026-09-28

### Added

- *(lockfile)* select the lockfile aube reads and writes ([#1649](https://github.com/aubepkg/aube/pull/1649))
- publish an agent skill with release packslips ([#1644](https://github.com/aubepkg/aube/pull/1644))
- support Bun 1.4 scoped overrides in bun.lock and package.json ([#1639](https://github.com/aubepkg/aube/pull/1639))

### Fixed

- *(import)* read Bun 1.4 lockfiles and link peer dependencies when importing ([#1638](https://github.com/aubepkg/aube/pull/1638))

### Other

- *(install)* avoid deep-copying indexes during peer remapping ([#1650](https://github.com/aubepkg/aube/pull/1650))

## [2.5.1](https://github.com/aubepkg/aube/compare/v2.5.0...v2.5.1) - 2026-09-27

### Other

- *(install)* cache clean OSV confirmations briefly ([#1631](https://github.com/aubepkg/aube/pull/1631))
- refresh benchmarks for v2.5.0 ([#1630](https://github.com/aubepkg/aube/pull/1630))
- *(release)* start aube about 0.6 ms faster on Linux by linking non-PIE ([#1625](https://github.com/aubepkg/aube/pull/1625))

## [2.5.0](https://github.com/aubepkg/aube/compare/v2.4.0...v2.5.0) - 2026-09-26

### Added

- *(update)* choose range or latest per package in --interactive ([#1612](https://github.com/aubepkg/aube/pull/1612))

### Fixed

- *(install)* recover after removing cache and lockfile ([#1613](https://github.com/aubepkg/aube/pull/1613))

### Other

- *(install)* reuse current state for explicit frozen installs ([#1615](https://github.com/aubepkg/aube/pull/1615))
- *(install)* prefilter bulk fresh-install advisory checks ([#1616](https://github.com/aubepkg/aube/pull/1616))
- refresh benchmarks for v2.4.0 ([#1608](https://github.com/aubepkg/aube/pull/1608))
- refresh benchmarks for v2.4.0 ([#1595](https://github.com/aubepkg/aube/pull/1595))

## [2.4.0](https://github.com/aubepkg/aube/compare/v2.3.0...v2.4.0) - 2026-09-25

### Added

- *(install)* reuse a hidden lockfile in node_modules when the lockfile is missing ([#1594](https://github.com/aubepkg/aube/pull/1594))

### Fixed

- *(install)* hold buffered tarball bytes against the budget until import ([#1605](https://github.com/aubepkg/aube/pull/1605))
- *(install)* strip verbatim prefix from Windows install root ([#1591](https://github.com/aubepkg/aube/pull/1591))
- *(update)* keep workspace member importers when updating at the root ([#1579](https://github.com/aubepkg/aube/pull/1579))

### Other

- *(install)* buffer small tarballs before starting their import ([#1604](https://github.com/aubepkg/aube/pull/1604))
- *(install)* skip reading back GVS links written this install ([#1603](https://github.com/aubepkg/aube/pull/1603))
- *(install)* cap blocking threads on Linux and skip per-file CAS chmod ([#1598](https://github.com/aubepkg/aube/pull/1598))
- refresh benchmarks for v2.3.0 ([#1593](https://github.com/aubepkg/aube/pull/1593))
- send bug reports to GitHub Issues ([#1583](https://github.com/aubepkg/aube/pull/1583))

## [2.3.0](https://github.com/aubepkg/aube/compare/v2.2.17...v2.3.0) - 2026-09-22

### Added

- *(linker)* bind installed CLIs to a host-managed Node runtime ([#1576](https://github.com/aubepkg/aube/pull/1576))

### Fixed

- *(lockfile)* keep patch hashes in aube-lock.yaml on re-resolve ([#1577](https://github.com/aubepkg/aube/pull/1577))
- *(scripts)* give lifecycle scripts a working npm_execpath when embedded ([#1565](https://github.com/aubepkg/aube/pull/1565))
- *(dlx)* deliver termination signals to the tool in shell mode ([#1562](https://github.com/aubepkg/aube/pull/1562))
- *(install)* restore the terminal on Ctrl-C and on panic ([#1560](https://github.com/aubepkg/aube/pull/1560))
- *(install)* restore terminal state when an install fails ([#1559](https://github.com/aubepkg/aube/pull/1559))
- *(install)* honor ignoreScripts from env, .npmrc, and workspace yaml ([#1552](https://github.com/aubepkg/aube/pull/1552))
- *(rebuild)* relink the full bin surface, not just dependency bins ([#1550](https://github.com/aubepkg/aube/pull/1550))
- *(install)* link transitive dep bins in hoisted node_modules/.bin ([#1548](https://github.com/aubepkg/aube/pull/1548))

## [2.2.17](https://github.com/aubepkg/aube/compare/v2.2.16...v2.2.17) - 2026-09-15

### Other

- update Cargo.lock dependencies

## [2.2.16](https://github.com/aubepkg/aube/compare/v2.2.15...v2.2.16) - 2026-09-13

### Fixed

- *(add)* install local tarballs by manifest name ([#1532](https://github.com/aubepkg/aube/pull/1532))

## [2.2.15](https://github.com/aubepkg/aube/compare/v2.2.14...v2.2.15) - 2026-09-12

### Fixed

- *(add)* distinguish unavailable embedded confirmations ([#1530](https://github.com/aubepkg/aube/pull/1530))

## [2.2.14](https://github.com/aubepkg/aube/compare/v2.2.13...v2.2.14) - 2026-09-11

### Fixed

- *(audit)* match GHSA IDs in URLs ([#1517](https://github.com/aubepkg/aube/pull/1517))

## [2.2.13](https://github.com/aubepkg/aube/compare/v2.2.12...v2.2.13) - 2026-09-09

### Other

- improve guides, references, and site design ([#1503](https://github.com/aubepkg/aube/pull/1503))

## [2.2.12](https://github.com/jdx/aube/compare/v2.2.11...v2.2.12) - 2026-09-05

### Fixed

- inline coderabbit configuration after repository transfer ([#1498](https://github.com/jdx/aube/pull/1498))

## [2.2.11](https://github.com/aubepkg/aube/compare/v2.2.9...v2.2.11) - 2026-09-05

### Fixed

- *(config)* redact credentials from command output ([#1483](https://github.com/aubepkg/aube/pull/1483))
- *(config)* preserve comments and order in config.toml ([#1480](https://github.com/aubepkg/aube/pull/1480))

### Other

- release v2.2.10 ([#1479](https://github.com/aubepkg/aube/pull/1479))

## [2.2.10](https://github.com/aubepkg/aube/compare/v2.2.9...v2.2.10) - 2026-09-05

### Fixed

- *(config)* redact credentials from command output ([#1483](https://github.com/aubepkg/aube/pull/1483))
- *(config)* preserve comments and order in config.toml ([#1480](https://github.com/aubepkg/aube/pull/1480))

## [2.2.9](https://github.com/jdx/aube/compare/v2.2.8...v2.2.9) - 2026-09-04

### Fixed

- *(release)* create arm64 target before mounting ([#1478](https://github.com/jdx/aube/pull/1478))

## [2.2.8](https://github.com/aubepkg/aube/compare/v2.2.7...v2.2.8) - 2026-09-04

### Other

- update Cargo.lock dependencies

## [2.2.7](https://github.com/jdx/aube/compare/v2.2.6...v2.2.7) - 2026-09-03

### Fixed

- *(release)* remove mbx check from arm64 image ([#1473](https://github.com/jdx/aube/pull/1473))

## [2.2.6](https://github.com/jdx/aube/compare/v2.2.5...v2.2.6) - 2026-09-03

### Fixed

- *(release)* restore focal arm64 build image ([#1470](https://github.com/jdx/aube/pull/1470))

## [2.2.5](https://github.com/aubepkg/aube/compare/v2.2.4...v2.2.5) - 2026-09-03

### Other

- move routine workflows to GitHub-hosted runners ([#1469](https://github.com/aubepkg/aube/pull/1469))
- move project to aubepkg and aube.sh ([#1460](https://github.com/aubepkg/aube/pull/1460))
- fix prose and content in docs and cli help ([#1455](https://github.com/aubepkg/aube/pull/1455))
- *(store)* direct-write Linux CAS under install lock ([#1430](https://github.com/aubepkg/aube/pull/1430))
- refresh benchmarks for v2.2.4 ([#1434](https://github.com/aubepkg/aube/pull/1434))

## [2.2.4](https://github.com/jdx/aube/compare/v2.2.3...v2.2.4) - 2026-08-31

### Fixed

- *(install)* trust locked packages without revalidation ([#1418](https://github.com/jdx/aube/pull/1418))

### Other

- refresh benchmarks for v2.2.3 ([#1417](https://github.com/jdx/aube/pull/1417))

## [2.2.3](https://github.com/jdx/aube/compare/v2.2.2...v2.2.3) - 2026-08-29

### Fixed

- *(release)* mount cached arm64 build target ([#1412](https://github.com/jdx/aube/pull/1412))

## [2.2.2](https://github.com/jdx/aube/compare/v2.2.1...v2.2.2) - 2026-08-29

### Fixed

- *(release)* mount writable home for arm64 pgo builds ([#1409](https://github.com/jdx/aube/pull/1409))

## [2.2.1](https://github.com/jdx/aube/compare/v2.2.0...v2.2.1) - 2026-08-29

### Fixed

- *(install)* repair stale cached node-gyp ([#1407](https://github.com/jdx/aube/pull/1407))
- *(install)* verify the already-linked shortcut against the expected target ([#1406](https://github.com/jdx/aube/pull/1406))
- *(install)* refresh bin shims after dependency builds ([#1404](https://github.com/jdx/aube/pull/1404))
- *(resolver)* match pnpm importer peer semantics ([#1399](https://github.com/jdx/aube/pull/1399))

### Other

- *(install)* validate trustPolicy from compact trust histories ([#1403](https://github.com/jdx/aube/pull/1403))
- *(install)* cut freshness and repeat-install overhead on large repos ([#1400](https://github.com/jdx/aube/pull/1400))
- refresh benchmarks for v2.2.0 ([#1384](https://github.com/jdx/aube/pull/1384))
- *(sponsors)* replace 37signals with omacom foundation ([#1380](https://github.com/jdx/aube/pull/1380))

## [2.2.0](https://github.com/jdx/aube/compare/v2.1.0...v2.2.0) - 2026-08-25

### Added

- *(embed)* expose node-gyp bootstrap ([#1365](https://github.com/jdx/aube/pull/1365))

### Fixed

- *(install)* bundle curated package extensions ([#1369](https://github.com/jdx/aube/pull/1369))

### Other

- refresh benchmarks for v2.1.0 ([#1372](https://github.com/jdx/aube/pull/1372))

## [2.1.0](https://github.com/jdx/aube/compare/v2.0.1...v2.1.0) - 2026-08-23

### Added

- *(run)* echo the script command line before running it ([#1358](https://github.com/jdx/aube/pull/1358))

### Fixed

- *(install)* apply global virtual store flags in ci ([#1355](https://github.com/jdx/aube/pull/1355))

### Other

- *(run)* exec final aubr script shell on unix ([#1360](https://github.com/jdx/aube/pull/1360))
- *(run)* reuse manifest and settings contexts ([#1359](https://github.com/jdx/aube/pull/1359))
- *(run)* exec plain script command lines without a shell ([#1363](https://github.com/jdx/aube/pull/1363))
- *(run)* only rewrite node-gyp shims when they change ([#1361](https://github.com/jdx/aube/pull/1361))
- *(run)* defer aubr install runtime startup ([#1357](https://github.com/jdx/aube/pull/1357))
- refresh benchmarks for v2.0.1 ([#1350](https://github.com/jdx/aube/pull/1350))

## [2.0.1](https://github.com/jdx/aube/compare/v1.41.0...v2.0.1) - 2026-08-23

### Added

- *(resolver)* [**breaking**] expose lowest-direct resolution mode ([#1345](https://github.com/jdx/aube/pull/1345))
- *(global)* [**breaking**] keep aube's global dirs under its own data root ([#1231](https://github.com/jdx/aube/pull/1231))
- *(util)* add EngineContext runtime embedder seam ([#1326](https://github.com/jdx/aube/pull/1326))
- *(store)* add structured prune previews ([#1321](https://github.com/jdx/aube/pull/1321))

### Fixed

- *(install)* preserve applied builds after cache cleanup ([#1339](https://github.com/jdx/aube/pull/1339))
- *(pack)* resolve catalog dependencies before archiving ([#1334](https://github.com/jdx/aube/pull/1334))
- *(resolver)* compact exact optional package histories ([#1315](https://github.com/jdx/aube/pull/1315))

### Other

- replace clap with usage ([#1336](https://github.com/jdx/aube/pull/1336))
- refresh benchmarks for v1.41.0 ([#1322](https://github.com/jdx/aube/pull/1322))
- *(store)* stream large tar entries into CAS ([#1318](https://github.com/jdx/aube/pull/1318))

## [1.41.0](https://github.com/jdx/aube/compare/v1.40.0...v1.41.0) - 2026-08-16

### Added

- *(cache)* add cache path command ([#1302](https://github.com/jdx/aube/pull/1302))
- *(catalog)* support catalogPrune setting ([#1308](https://github.com/jdx/aube/pull/1308))

### Fixed

- *(resolver)* avoid lowest-direct API break ([#1311](https://github.com/jdx/aube/pull/1311))
- *(settings)* validate package extensions ([#1304](https://github.com/jdx/aube/pull/1304))
- *(sbom)* filter unsupported optional packages ([#1309](https://github.com/jdx/aube/pull/1309))
- *(resolver)* separate lowest-direct resolution ([#1307](https://github.com/jdx/aube/pull/1307))
- *(install)* enable embedded memory diagnostics ([#1303](https://github.com/jdx/aube/pull/1303))
- *(linker)* repair stale nested gvs links ([#1299](https://github.com/jdx/aube/pull/1299))
- *(install)* track actual hoisted direct entries ([#1295](https://github.com/jdx/aube/pull/1295))

### Other

- *(remove)* prune lockfile without resolution ([#1306](https://github.com/jdx/aube/pull/1306))
- refresh benchmarks for v1.40.0 ([#1290](https://github.com/jdx/aube/pull/1290))

## [1.40.0](https://github.com/jdx/aube/compare/v1.39.0...v1.40.0) - 2026-08-13

### Added

- *(embed)* report lifecycle script output ([#1284](https://github.com/jdx/aube/pull/1284))

### Other

- refresh benchmarks for v1.39.0 ([#1285](https://github.com/jdx/aube/pull/1285))
- Update Star History chart links with sealed tokens

## [1.39.0](https://github.com/jdx/aube/compare/v1.38.1...v1.39.0) - 2026-08-12

### Added

- *(manifest)* make workspace yaml preservation optional ([#1278](https://github.com/jdx/aube/pull/1278))
- *(lockfile)* add configurable creation format ([#1271](https://github.com/jdx/aube/pull/1271))

### Fixed

- *(store)* prune unused global virtual store entries ([#1273](https://github.com/jdx/aube/pull/1273))
- *(runtime)* enforce aube devEngines version errors ([#1269](https://github.com/jdx/aube/pull/1269))

### Other

- refresh benchmarks for v1.38.1 ([#1257](https://github.com/jdx/aube/pull/1257))
- *(deps)* simplify cargo version requirements ([#1254](https://github.com/jdx/aube/pull/1254))

## [1.38.1](https://github.com/jdx/aube/compare/v1.38.0...v1.38.1) - 2026-08-10

### Fixed

- *(update)* keep no-save resolutions within range ([#1247](https://github.com/jdx/aube/pull/1247))
- *(linker)* resolve symlinks in POSIX shims ([#1249](https://github.com/jdx/aube/pull/1249))
- *(install)* filter cold per-project materialization ([#1253](https://github.com/jdx/aube/pull/1253))

### Other

- refresh benchmarks for v1.38.0 ([#1244](https://github.com/jdx/aube/pull/1244))

## [1.38.0](https://github.com/jdx/aube/compare/v1.37.0...v1.38.0) - 2026-08-07

### Added

- *(embed)* add per-install storage overrides ([#1239](https://github.com/jdx/aube/pull/1239))
- *(store)* add --dry-run to store prune ([#1228](https://github.com/jdx/aube/pull/1228))
- *(sbom)* include package license metadata ([#1208](https://github.com/jdx/aube/pull/1208))

### Fixed

- *(linker)* share hoisted deps across workspace importers ([#1243](https://github.com/jdx/aube/pull/1243))
- *(install)* canonicalize isolated dependency build paths ([#1238](https://github.com/jdx/aube/pull/1238))
- *(store)* fail closed on incomplete index scans ([#1237](https://github.com/jdx/aube/pull/1237))
- *(install)* route deprecation warnings through embedder output ([#1236](https://github.com/jdx/aube/pull/1236))
- *(unlink)* keep GVS-backed deps out of bare unlink ([#1230](https://github.com/jdx/aube/pull/1230))
- *(global)* unlink global bins when the shared virtual store is on ([#1232](https://github.com/jdx/aube/pull/1232))
- *(deps)* update rust crate clap_usage to v5 ([#1229](https://github.com/jdx/aube/pull/1229))
- *(deploy)* preserve workspace dependency patches ([#1213](https://github.com/jdx/aube/pull/1213))
- *(runtime)* preserve workspace bins through nested shims ([#1207](https://github.com/jdx/aube/pull/1207))

### Other

- refresh benchmarks for v1.37.0 ([#1211](https://github.com/jdx/aube/pull/1211))
- *(link)* global link registry lives in the cache dir, not $AUBE_HOME ([#1205](https://github.com/jdx/aube/pull/1205))
- refresh benchmarks for v1.37.0 ([#1206](https://github.com/jdx/aube/pull/1206))

## [1.37.0](https://github.com/jdx/aube/compare/v1.36.0...v1.37.0) - 2026-07-31

### Added

- *(scripts)* use pnpm trusted dependency list ([#1199](https://github.com/jdx/aube/pull/1199))
- *(embed)* allow runtimes to leave PATH unchanged ([#1189](https://github.com/jdx/aube/pull/1189))

### Fixed

- *(add)* trust exact popular package names ([#1198](https://github.com/jdx/aube/pull/1198))
- *(patch)* preserve existing patches and refresh hashes ([#1196](https://github.com/jdx/aube/pull/1196))
- *(update)* warn when release age hides upgrades ([#1193](https://github.com/jdx/aube/pull/1193))
- *(update)* honor release age in upgrade reports ([#1192](https://github.com/jdx/aube/pull/1192))
- *(embed)* keep wrapper node first on PATH ([#1188](https://github.com/jdx/aube/pull/1188))
- *(runtime)* keep activated shims in script PATH ([#1187](https://github.com/jdx/aube/pull/1187))
- *(licenses)* resolve packages from hoisted layout ([#1183](https://github.com/jdx/aube/pull/1183))

### Other

- refresh benchmarks for v1.36.0 ([#1185](https://github.com/jdx/aube/pull/1185))

## [1.36.0](https://github.com/jdx/aube/compare/v1.35.0...v1.36.0) - 2026-07-29

### Added

- *(publish)* support publishConfig.name ([#1176](https://github.com/jdx/aube/pull/1176))
- *(install)* run pnpm devPreinstall hook ([#1177](https://github.com/jdx/aube/pull/1177))
- *(manifest)* preserve existing indentation in package.json ([#1171](https://github.com/jdx/aube/pull/1171))

### Fixed

- *(update)* stabilize recursive workspace updates ([#1180](https://github.com/jdx/aube/pull/1180))
- *(outdated)* exclude auto-installed peers ([#1178](https://github.com/jdx/aube/pull/1178))

### Other

- refresh benchmarks for v1.35.0 ([#1172](https://github.com/jdx/aube/pull/1172))

### Security

- strip Unicode formatting from terminal output ([#1181](https://github.com/jdx/aube/pull/1181))

## [1.35.0](https://github.com/jdx/aube/compare/v1.34.0...v1.35.0) - 2026-07-28

### Added

- *(embed)* add configurable workspace discovery ([#1169](https://github.com/jdx/aube/pull/1169))
- *(embed)* expose package manifest types ([#1168](https://github.com/jdx/aube/pull/1168))
- *(add)* block new and lookalike package names ([#1157](https://github.com/jdx/aube/pull/1157))
- *(add)* route embedded confirmations through host handlers ([#1154](https://github.com/jdx/aube/pull/1154))
- *(settings)* let cacheDir relocate the global virtual store ([#1146](https://github.com/jdx/aube/pull/1146))
- *(trust)* add package publishing checks ([#1144](https://github.com/jdx/aube/pull/1144))

### Fixed

- *(update)* update catalog entries selected for upgrade ([#1166](https://github.com/jdx/aube/pull/1166))
- *(list)* accept --lockfile-only ([#1161](https://github.com/jdx/aube/pull/1161))
- *(clean)* preserve third-party caches ([#1163](https://github.com/jdx/aube/pull/1163))
- *(config)* ignore unsupported allowBuilds npmrc values ([#1159](https://github.com/jdx/aube/pull/1159))
- *(install)* preserve platform optionals with supported architectures ([#1156](https://github.com/jdx/aube/pull/1156))
- *(add)* trust locked packages without embedded prompts ([#1143](https://github.com/jdx/aube/pull/1143))
- launch native package bins directly ([#1141](https://github.com/jdx/aube/pull/1141))

### Other

- refresh benchmarks for v1.34.0 ([#1124](https://github.com/jdx/aube/pull/1124))

## [1.34.0](https://github.com/jdx/aube/compare/v1.33.1...v1.34.0) - 2026-07-27

### Added

- *(completion)* add aubx and dynamic value completers ([#1130](https://github.com/jdx/aube/pull/1130))
- *(usage)* declare what each command does to the world ([#1122](https://github.com/jdx/aube/pull/1122))

### Fixed

- *(resolver)* never prefer a deprecated version inside a range ([#1136](https://github.com/jdx/aube/pull/1136))
- *(install)* clear progress row for no-op installs ([#1132](https://github.com/jdx/aube/pull/1132))
- *(runtime)* replace activated shims atomically ([#1131](https://github.com/jdx/aube/pull/1131))
- *(runtime)* keep activated shims stable across upgrades ([#1129](https://github.com/jdx/aube/pull/1129))
- *(run)* complete package scripts through aubr ([#1128](https://github.com/jdx/aube/pull/1128))

### Other

- *(install)* prioritize opencode-ai builds ([#1127](https://github.com/jdx/aube/pull/1127))

## [1.33.1](https://github.com/jdx/aube/compare/v1.33.0...v1.33.1) - 2026-07-25

### Fixed

- *(install)* restore animated progress bar in interactive terminals ([#1117](https://github.com/jdx/aube/pull/1117))
- *(install)* bootstrap node-gyp in-process instead of re-execing aube ([#1114](https://github.com/jdx/aube/pull/1114))

## [1.33.0](https://github.com/jdx/aube/compare/v1.32.0...v1.33.0) - 2026-07-25

### Added

- *(run)* complete package.json scripts in shell completions ([#1108](https://github.com/jdx/aube/pull/1108))
- *(embed)* let hosts wrap the Node runtime, not just select one ([#1086](https://github.com/jdx/aube/pull/1086))
- *(settings)* adopt canonical update and audit sections ([#1104](https://github.com/jdx/aube/pull/1104))
- *(release)* support version from-git ([#1102](https://github.com/jdx/aube/pull/1102))
- *(runtime)* detect FreeBSD as a supported host platform ([#1084](https://github.com/jdx/aube/pull/1084))

### Fixed

- *(run)* start script picker in search mode and prevent wrapping ([#1109](https://github.com/jdx/aube/pull/1109))
- *(linker)* expose global virtual store to Vite ([#1106](https://github.com/jdx/aube/pull/1106))
- *(linker)* apply registry-name patches to npm-aliased installs ([#1085](https://github.com/jdx/aube/pull/1085))

### Other

- refresh benchmarks for v1.32.0 ([#1080](https://github.com/jdx/aube/pull/1080))

### Security

- *(login)* cap web token responses ([#1103](https://github.com/jdx/aube/pull/1103))

## [1.32.0](https://github.com/jdx/aube/compare/v1.31.0...v1.32.0) - 2026-07-22

### Added

- *(embed)* let hosts supply the node runtime for lifecycle scripts ([#1079](https://github.com/jdx/aube/pull/1079))

### Other

- refresh benchmarks for v1.31.0 ([#1072](https://github.com/jdx/aube/pull/1072))

## [1.31.0](https://github.com/jdx/aube/compare/v1.30.0...v1.31.0) - 2026-07-21

### Added

- *(aube)* make the crate embeddable without the publish/DNS stack ([#1069](https://github.com/jdx/aube/pull/1069))

## [1.30.0](https://github.com/jdx/aube/compare/v1.29.1...v1.30.0) - 2026-07-20

### Added

- make library crates embeddable at MSRV 1.91 with backend-agnostic features ([#1068](https://github.com/jdx/aube/pull/1068))
- *(exec)* image-replace the tool on standalone terminal runs ([#1067](https://github.com/jdx/aube/pull/1067))

### Fixed

- *(dlx)* tear down spawned tool when aube is terminated ([#1065](https://github.com/jdx/aube/pull/1065))

### Other

- satisfy nightly clippy (question_mark, fetch_update) ([#1066](https://github.com/jdx/aube/pull/1066))
- refresh benchmarks for v1.29.1 ([#1060](https://github.com/jdx/aube/pull/1060))

## [1.29.1](https://github.com/jdx/aube/compare/v1.29.0...v1.29.1) - 2026-07-16

### Fixed

- *(add)* honor minimumReleaseAge when pinning manifest versions ([#1056](https://github.com/jdx/aube/pull/1056))

## [1.29.0](https://github.com/jdx/aube/compare/v1.28.0...v1.29.0) - 2026-07-16

### Other

- refresh benchmarks for v1.28.0 ([#1050](https://github.com/jdx/aube/pull/1050))

## [1.28.0](https://github.com/jdx/aube/compare/v1.27.0...v1.28.0) - 2026-07-16

### Added

- *(packaging)* add production Node-API embedding ([#1025](https://github.com/jdx/aube/pull/1025))
- add stable Rust embedding API ([#1042](https://github.com/jdx/aube/pull/1042))
- *(install)* add embedder control hooks ([#1036](https://github.com/jdx/aube/pull/1036))

### Fixed

- *(install)* refresh changed file directory dependencies ([#1034](https://github.com/jdx/aube/pull/1034))

### Other

- refresh benchmarks for v1.27.0 ([#1041](https://github.com/jdx/aube/pull/1041))

## [1.27.0](https://github.com/jdx/aube/compare/v1.26.0...v1.27.0) - 2026-07-13

### Added

- *(access)* manage registry package access ([#1012](https://github.com/jdx/aube/pull/1012))
- *(scripts)* allow git repository build approvals ([#1010](https://github.com/jdx/aube/pull/1010))

### Fixed

- *(publish)* redact inline registry credentials ([#1009](https://github.com/jdx/aube/pull/1009))
- *(install)* ignore stale pnpm patch entries ([#1022](https://github.com/jdx/aube/pull/1022))
- *(add)* accept dangerously-allow-all-builds ([#1016](https://github.com/jdx/aube/pull/1016))

### Other

- *(install)* isolate runtime and script state ([#1027](https://github.com/jdx/aube/pull/1027))
- *(install)* make explicit installs reentrant ([#1026](https://github.com/jdx/aube/pull/1026))
- refresh benchmarks for v1.26.0 ([#1002](https://github.com/jdx/aube/pull/1002))

## [1.26.0](https://github.com/jdx/aube/compare/v1.25.2...v1.26.0) - 2026-07-06

### Added

- *(scripts)* pass resolved proxy to lifecycle scripts ([#996](https://github.com/jdx/aube/pull/996))
- *(bin)* accept pnpm's -w/--workspace-root flag ([#993](https://github.com/jdx/aube/pull/993))
- add bugs command ([#992](https://github.com/jdx/aube/pull/992))
- add prefix command ([#991](https://github.com/jdx/aube/pull/991))

### Fixed

- *(lockfile)* gate tarball integrity parse errors on strict mode ([#995](https://github.com/jdx/aube/pull/995))
- *(resolver)* reject malformed jsr package names ([#990](https://github.com/jdx/aube/pull/990))

### Other

- Update sponsor references for jdx.dev ([#978](https://github.com/jdx/aube/pull/978))
- refresh benchmarks for v1.25.2 ([#975](https://github.com/jdx/aube/pull/975))

## [1.25.2](https://github.com/jdx/aube/compare/v1.25.1...v1.25.2) - 2026-07-01

### Other

- refresh benchmarks for v1.25.1 ([#962](https://github.com/jdx/aube/pull/962))
- *(install)* overlap cold-install lockfile write with the link tail ([#961](https://github.com/jdx/aube/pull/961))

## [1.25.1](https://github.com/jdx/aube/compare/v1.25.0...v1.25.1) - 2026-06-25

### Other

- refresh benchmarks for v1.25.0 ([#947](https://github.com/jdx/aube/pull/947))

## [1.25.0](https://github.com/jdx/aube/compare/v1.24.0...v1.25.0) - 2026-06-25

### Added

- *(runtime)* add shell-activated tool shims ([#945](https://github.com/jdx/aube/pull/945))
- *(resolver)* support globs and version unions in minimumReleaseAgeExclude ([#941](https://github.com/jdx/aube/pull/941))

### Fixed

- *(install)* preserve npm optional natives ([#942](https://github.com/jdx/aube/pull/942))
- *(install)* move computed-integrity tests to end of module ([#940](https://github.com/jdx/aube/pull/940))

### Other

- refresh benchmarks for v1.24.0 ([#937](https://github.com/jdx/aube/pull/937))

## [1.24.0](https://github.com/jdx/aube/compare/v1.23.0...v1.24.0) - 2026-06-23

### Added

- *(config)* add managed hardening config ([#935](https://github.com/jdx/aube/pull/935))
- *(sbom)* exclude peer-only components ([#934](https://github.com/jdx/aube/pull/934))
- *(install)* add dry-run resolution preview ([#927](https://github.com/jdx/aube/pull/927))
- *(sbom)* mark dev-only CycloneDX components ([#926](https://github.com/jdx/aube/pull/926))
- *(view)* infer package name from manifest ([#925](https://github.com/jdx/aube/pull/925))

### Fixed

- *(install)* persist computed tarball integrity ([#933](https://github.com/jdx/aube/pull/933))
- *(run)* honor recursive no-bail exits ([#928](https://github.com/jdx/aube/pull/928))
- *(install)* validate trust policy on lockfile reuse ([#929](https://github.com/jdx/aube/pull/929))
- *(add)* check exact pins with versioned OSV gate ([#923](https://github.com/jdx/aube/pull/923))

### Other

- refresh benchmarks for v1.23.0 ([#922](https://github.com/jdx/aube/pull/922))

## [1.23.0](https://github.com/jdx/aube/compare/v1.22.0...v1.23.0) - 2026-06-21

### Fixed

- *(audit)* pnpm-compatible {advisories, metadata} JSON shape ([#900](https://github.com/jdx/aube/pull/900))
- *(outdated)* support global packages ([#910](https://github.com/jdx/aube/pull/910))

### Other

- refresh benchmarks for v1.22.0 ([#907](https://github.com/jdx/aube/pull/907))

## [1.22.0](https://github.com/jdx/aube/compare/v1.21.0...v1.22.0) - 2026-06-17

### Added

- *(registry)* support scope-specific auth tokens ([#899](https://github.com/jdx/aube/pull/899))

### Fixed

- *(install)* verify tarball urls against packuments ([#905](https://github.com/jdx/aube/pull/905))
- *(embedder)* honor the embedder profile in the install banner and cache/name sites ([#888](https://github.com/jdx/aube/pull/888))
- *(install)* close pnpm-lock.yaml parity and re-resolution gaps ([#896](https://github.com/jdx/aube/pull/896))
- *(install)* keep nested pnpm-workspace.yaml as a hard workspace boundary ([#889](https://github.com/jdx/aube/pull/889))
- *(lockfile)* close pnpm-lock.yaml formatting and field parity gaps ([#893](https://github.com/jdx/aube/pull/893))
- *(install)* repair member installs under sharedWorkspaceLockfile=false ([#891](https://github.com/jdx/aube/pull/891))

### Other

- *(commands)* return exit codes instead of process::exit (lib-embed safety) ([#897](https://github.com/jdx/aube/pull/897))
- refresh benchmarks for v1.21.0 ([#890](https://github.com/jdx/aube/pull/890))

## [1.21.0](https://github.com/jdx/aube/compare/v1.20.0...v1.21.0) - 2026-06-13

### Added

- *(lockfile)* emit packageExtensionsChecksum and pnpmfileChecksum for pnpm parity ([#883](https://github.com/jdx/aube/pull/883))

### Fixed

- *(install)* map peer-suffixed source deps to their canonical store index ([#885](https://github.com/jdx/aube/pull/885))
- *(install)* write the root workspace lockfile under sharedWorkspaceLockfile=false ([#882](https://github.com/jdx/aube/pull/882))
- *(packaging)* restore endevco npm scope ([#887](https://github.com/jdx/aube/pull/887))
- *(install)* stop double-counting link deps in the progress bar ([#884](https://github.com/jdx/aube/pull/884))

## [1.20.0](https://github.com/jdx/aube/compare/v1.19.0...v1.20.0) - 2026-06-13

### Added

- *(scripts)* match pnpm's full npm_* env for lifecycle & run scripts ([#879](https://github.com/jdx/aube/pull/879))
- embeddable Embedder profile (compile-time pluggability) ([#862](https://github.com/jdx/aube/pull/862))

### Fixed

- *(install)* preserve each member's lockfile format under sharedWorkspaceLockfile=false ([#880](https://github.com/jdx/aube/pull/880))
- *(linker)* resolve git deps in global virtual store ([#857](https://github.com/jdx/aube/pull/857))

### Other

- link to all sponsors ([#876](https://github.com/jdx/aube/pull/876))
- refresh benchmarks for v1.19.0 ([#866](https://github.com/jdx/aube/pull/866))

## [1.19.0](https://github.com/jdx/aube/compare/v1.18.2...v1.19.0) - 2026-06-11

### Added

- *(runtime)* node version switching and aube self-version management ([#861](https://github.com/jdx/aube/pull/861))

### Fixed

- *(scripts)* match URL source build approvals ([#860](https://github.com/jdx/aube/pull/860))
- *(scripts)* require source keys for build approvals ([#858](https://github.com/jdx/aube/pull/858))
- *(install)* warn on deprecated override refs ([#859](https://github.com/jdx/aube/pull/859))

### Other

- refresh benchmarks for v1.18.2 ([#851](https://github.com/jdx/aube/pull/851))

## [1.18.2](https://github.com/jdx/aube/compare/v1.18.1...v1.18.2) - 2026-06-08

### Other

- migrate project links to jdx ([#845](https://github.com/jdx/aube/pull/845))

## [1.18.1](https://github.com/jdx/aube/compare/v1.18.0...v1.18.1) - 2026-06-07

### Fixed

- *(install)* regenerate conflicted lockfiles ([#843](https://github.com/jdx/aube/pull/843))
- *(update)* support global updates ([#840](https://github.com/jdx/aube/pull/840))

### Other

- refresh benchmarks for v1.18.0 ([#841](https://github.com/jdx/aube/pull/841))

### Security

- *(install)* verify lockfile tarball URLs ([#842](https://github.com/jdx/aube/pull/842))

## [1.18.0](https://github.com/jdx/aube/compare/v1.17.1...v1.18.0) - 2026-06-04

### Added

- add sponsors command ([#824](https://github.com/jdx/aube/pull/824))

### Fixed

- *(publish)* normalize repository field ([#826](https://github.com/jdx/aube/pull/826))

### Other

- refresh benchmarks for v1.17.1 ([#820](https://github.com/jdx/aube/pull/820))

## [1.17.1](https://github.com/jdx/aube/compare/v1.17.0...v1.17.1) - 2026-05-31

### Other

- *(ci)* switch back to namespace runners ([#819](https://github.com/jdx/aube/pull/819))

## [1.17.0](https://github.com/jdx/aube/compare/v1.16.1...v1.17.0) - 2026-05-31

### Added

- *(linker)* add hoisting limits ([#809](https://github.com/jdx/aube/pull/809))
- *(resolver)* trust staged publishes ([#810](https://github.com/jdx/aube/pull/810))

### Fixed

- *(dist-tag)* support otp writes ([#811](https://github.com/jdx/aube/pull/811))

### Other

- *(deps)* bump sha2 from 0.10.9 to 0.11.0 ([#790](https://github.com/jdx/aube/pull/790))
- *(ci)* switch to github-hosted runners ([#814](https://github.com/jdx/aube/pull/814))
- refresh benchmarks for v1.16.1 ([#808](https://github.com/jdx/aube/pull/808))
- *(deps)* bump toml from 0.8.23 to 1.1.2+spec-1.1.0 ([#796](https://github.com/jdx/aube/pull/796))

## [1.16.1](https://github.com/jdx/aube/compare/v1.16.0...v1.16.1) - 2026-05-29

### Fixed

- *(publish)* normalize semver metadata ([#806](https://github.com/jdx/aube/pull/806))
- *(add)* accept linkWorkspacePackages deep ([#799](https://github.com/jdx/aube/pull/799))

### Other

- *(deps)* bump sha1 from 0.10.6 to 0.11.0 ([#797](https://github.com/jdx/aube/pull/797))
- refresh benchmarks for v1.16.0 ([#787](https://github.com/jdx/aube/pull/787))

### Security

- *(linker)* reject unsafe package aliases ([#800](https://github.com/jdx/aube/pull/800))

## [1.16.0](https://github.com/jdx/aube/compare/v1.15.0...v1.16.0) - 2026-05-25

### Added

- *(pnpm)* catch up with pnpm 11 parity ([#761](https://github.com/jdx/aube/pull/761))
- *(publish)* add npm stage fallback ([#762](https://github.com/jdx/aube/pull/762))

### Fixed

- *(resolver)* pin hosted git tarball integrity ([#783](https://github.com/jdx/aube/pull/783))
- *(publish)* prompt for OTP on registry challenge ([#767](https://github.com/jdx/aube/pull/767))
- *(publish)* support npm trusted publishing auth ([#763](https://github.com/jdx/aube/pull/763))
- *(update)* include root package in workspace version map ([#757](https://github.com/jdx/aube/pull/757))
- *(lockfile)* avoid lossy npm metadata drift rewrites ([#753](https://github.com/jdx/aube/pull/753))

### Other

- *(deps)* bump hickory dns stack ([#780](https://github.com/jdx/aube/pull/780))
- clarify prune commands ([#758](https://github.com/jdx/aube/pull/758))
- refresh benchmarks for v1.15.0 ([#750](https://github.com/jdx/aube/pull/750))
- *(commands)* split command-wide helpers ([#749](https://github.com/jdx/aube/pull/749))
- *(deploy)* split deploy.rs into staging/injection/rewrite/filtering submodules ([#748](https://github.com/jdx/aube/pull/748))
- *(add)* split command flow helpers ([#746](https://github.com/jdx/aube/pull/746))
- split main startup helpers ([#744](https://github.com/jdx/aube/pull/744))
- *(add)* split add.rs into spec/manifest/global submodules ([#740](https://github.com/jdx/aube/pull/740))
- *(install)* split orchestration setup ([#739](https://github.com/jdx/aube/pull/739))

## [1.15.0](https://github.com/jdx/aube/compare/v1.14.1...v1.15.0) - 2026-05-17

### Added

- *(yarn)* support berry portal and exec protocols ([#729](https://github.com/jdx/aube/pull/729))
- *(add)* add deny-build flag ([#730](https://github.com/jdx/aube/pull/730))
- *(yarn)* support berry patch protocol ([#728](https://github.com/jdx/aube/pull/728))

### Fixed

- *(update)* keep member updates on workspace lockfile ([#732](https://github.com/jdx/aube/pull/732))
- *(bun)* apply top-level patchedDependencies ([#724](https://github.com/jdx/aube/pull/724))

### Other

- refresh benchmarks for v1.14.1 ([#721](https://github.com/jdx/aube/pull/721))
- *(install)* split resolve phase ([#715](https://github.com/jdx/aube/pull/715))
- *(install)* split finalize phase ([#712](https://github.com/jdx/aube/pull/712))
- *(install)* split link phase ([#711](https://github.com/jdx/aube/pull/711))
- *(install)* split layout resolution ([#708](https://github.com/jdx/aube/pull/708))

## [1.14.1](https://github.com/jdx/aube/compare/v1.14.0...v1.14.1) - 2026-05-15

### Other

- *(install)* split fetch pipeline ([#704](https://github.com/jdx/aube/pull/704))
- *(install)* split pipeline modules ([#702](https://github.com/jdx/aube/pull/702))
- *(install)* split helper modules ([#698](https://github.com/jdx/aube/pull/698))

## [1.14.0](https://github.com/jdx/aube/compare/v1.13.1...v1.14.0) - 2026-05-14

### Added

- *(install)* add OSV bloom-filter prefilter for lockfile installs ([#680](https://github.com/jdx/aube/pull/680))
- *(install)* content-sniff dep lifecycle scripts before approve-builds ([#685](https://github.com/jdx/aube/pull/685))

### Other

- refresh benchmarks for v1.13.1 ([#687](https://github.com/jdx/aube/pull/687))

## [1.13.1](https://github.com/jdx/aube/compare/v1.13.0...v1.13.1) - 2026-05-14

### Fixed

- *(install)* pass version to OSV in transitive MAL-* check ([#682](https://github.com/jdx/aube/pull/682))

## [1.13.0](https://github.com/jdx/aube/compare/v1.12.0...v1.13.0) - 2026-05-13

### Added

- *(install)* route OSV checks live-API vs local mirror by fresh-resolution ([#678](https://github.com/jdx/aube/pull/678))
- *(add)* skip supply-chain gates on private packages + allowlist globs ([#673](https://github.com/jdx/aube/pull/673))
- *(install)* bun-compatible security scanner ([#657](https://github.com/jdx/aube/pull/657))
- *(add)* block malicious packages via OSV + prompt on low downloads ([#656](https://github.com/jdx/aube/pull/656))
- *(install)* stop auto-seeding allowBuilds placeholders in package.json ([#662](https://github.com/jdx/aube/pull/662))

### Fixed

- *(add)* clarify --allow-build help and let it flip an existing deny ([#660](https://github.com/jdx/aube/pull/660))
- *(linker)* anchor windows bin-shim relative path on the surface tree ([#659](https://github.com/jdx/aube/pull/659))
- *(global)* unlink hash pointer via remove_dir fallback on Windows ([#658](https://github.com/jdx/aube/pull/658))

### Other

- *(install)* delete pre-resolver direct-dep packument prefetch ([#672](https://github.com/jdx/aube/pull/672))
- refresh benchmarks for v1.12.0 ([#625](https://github.com/jdx/aube/pull/625))

## [1.12.0](https://github.com/jdx/aube/compare/v1.11.0...v1.12.0) - 2026-05-12

### Added

- *(config)* scope .npmrc to npm-shared keys, route aube settings to config.toml, support dotted map writes ([#634](https://github.com/jdx/aube/pull/634))
- *(install)* polish install progress display ([#616](https://github.com/jdx/aube/pull/616))

### Fixed

- *(install)* hoist bun.lock peer-only packages before GC ([#639](https://github.com/jdx/aube/pull/639))
- *(update)* correct version lookup for direct deps shadowed by transitives ([#636](https://github.com/jdx/aube/pull/636))
- *(install)* co-locate cached indexes with CAS + verified probe self-heal ([#635](https://github.com/jdx/aube/pull/635))
- *(update)* preserve cross-platform optionals and time entries ([#637](https://github.com/jdx/aube/pull/637))
- *(install)* ignore engines.pnpm to stop spurious version warnings ([#633](https://github.com/jdx/aube/pull/633))
- *(install)* run peer-context pass on bun.lock imports ([#619](https://github.com/jdx/aube/pull/619))
- *(add)* forward --allow-build to global installs ([#620](https://github.com/jdx/aube/pull/620))

### Other

- refresh benchmarks for v1.11.0 ([#622](https://github.com/jdx/aube/pull/622))

## [1.11.0](https://github.com/jdx/aube/compare/v1.10.4...v1.11.0) - 2026-05-11

### Added

- *(outdated, update)* wire `-w/--workspace-root` to retarget cwd at workspace root ([#614](https://github.com/jdx/aube/pull/614))
- *(install)* fill resolving bar against a real denominator ([#611](https://github.com/jdx/aube/pull/611))
- *(config)* scope-split settings precedence; project config.toml support ([#608](https://github.com/jdx/aube/pull/608))
- *(deploy)* accept --offline and --prefer-offline ([#606](https://github.com/jdx/aube/pull/606))

### Fixed

- *(linker)* point bin shim NODE_PATH at the hidden modules dir ([#613](https://github.com/jdx/aube/pull/613))
- address several bugs reported in #602 ([#610](https://github.com/jdx/aube/pull/610))
- *(install)* surface materializer error instead of generic channel-closed message ([#607](https://github.com/jdx/aube/pull/607))
- *(progress)* clamp reused on downward set_total rebase ([#609](https://github.com/jdx/aube/pull/609))
- *(config)* preserve symlinked ~/.config/aube/config.toml on write ([#605](https://github.com/jdx/aube/pull/605))
- *(install)* probe link strategy against the actual destination dir ([#604](https://github.com/jdx/aube/pull/604))
- *(registry)* coalesce slow-metadata warnings into one resolve summary ([#592](https://github.com/jdx/aube/pull/592))

### Other

- *(store)* direct-write CAS fast path on macOS under exclusive install lock ([#615](https://github.com/jdx/aube/pull/615))
- refresh benchmarks for v1.10.4 ([#600](https://github.com/jdx/aube/pull/600))

## [1.10.3](https://github.com/jdx/aube/compare/v1.10.2...v1.10.3) - 2026-05-10

### Other

- update Cargo.lock dependencies

## [1.10.1](https://github.com/jdx/aube/compare/v1.10.0...v1.10.1) - 2026-05-10

### Fixed

- *(deploy)* resolve catalog: refs and accept versionless packages ([#574](https://github.com/jdx/aube/pull/574))
- *(install)* pad pkg counts and drop ETA placeholder in progress UI ([#570](https://github.com/jdx/aube/pull/570))

### Other

- refresh benchmarks for v1.10.0 ([#571](https://github.com/jdx/aube/pull/571))
- refresh benchmarks for v1.10.0 ([#566](https://github.com/jdx/aube/pull/566))

## [1.10.0](https://github.com/jdx/aube/compare/v1.9.1...v1.10.0) - 2026-05-10

### Added

- *(install)* show post-install dependency summary ([#559](https://github.com/jdx/aube/pull/559))
- *(update)* add --lockfile-only flag ([#560](https://github.com/jdx/aube/pull/560))
- *(cli)* finish recursive-run flags and parallel output ([#545](https://github.com/jdx/aube/pull/545))
- *(diag)* instrument install and add aube diag subcommand ([#547](https://github.com/jdx/aube/pull/547))
- *(add)* linkWorkspacePackages + saveWorkspaceProtocol ([#539](https://github.com/jdx/aube/pull/539))

### Fixed

- *(workspace)* three workspace install correctness fixes from pnpm test port ([#564](https://github.com/jdx/aube/pull/564))
- *(update)* keep filtered workspace lockfile at root ([#558](https://github.com/jdx/aube/pull/558))
- *(pnpmfile)* fail install when readPackage returns non-object ([#562](https://github.com/jdx/aube/pull/562))
- *(workspace)* include root in filtered runs ([#556](https://github.com/jdx/aube/pull/556))
- *(update)* add interactive picker ([#552](https://github.com/jdx/aube/pull/552))
- *(deploy)* preserve filtered packages missing version ([#549](https://github.com/jdx/aube/pull/549))
- *(install)* inherit build approvals for git prepare ([#546](https://github.com/jdx/aube/pull/546))
- *(cli)* skip verify-deps inside lifecycle scripts ([#538](https://github.com/jdx/aube/pull/538))
- *(install)* require approve-builds selection ([#537](https://github.com/jdx/aube/pull/537))

### Other

- refresh benchmarks for v1.9.1 ([#555](https://github.com/jdx/aube/pull/555))
- lead hero with auto-install promise over speed ([#557](https://github.com/jdx/aube/pull/557))
- add global virtual store page ([#550](https://github.com/jdx/aube/pull/550))
- *(install)* adaptive limiter + tarball http1 split ([#548](https://github.com/jdx/aube/pull/548))
- refresh benchmarks for v1.9.1 ([#534](https://github.com/jdx/aube/pull/534))
- refresh benchmarks for v1.9.0 ([#532](https://github.com/jdx/aube/pull/532))

## [1.9.1](https://github.com/jdx/aube/compare/v1.9.0...v1.9.1) - 2026-05-06

### Added

- *(install)* aube-util::http module + pre-resolver prefetch + cold-path optimizations ([#529](https://github.com/jdx/aube/pull/529))

### Fixed

- *(cli)* skip registry for workspace deps ([#523](https://github.com/jdx/aube/pull/523))
- *(run)* add node-gyp bootstrap to script PATH ([#518](https://github.com/jdx/aube/pull/518))

### Other

- *(install)* pipeline per-project materialize into fetch phase ([#527](https://github.com/jdx/aube/pull/527))
- refresh benchmarks for v1.9.0 ([#525](https://github.com/jdx/aube/pull/525))
- cold install pipeline overhaul ([#522](https://github.com/jdx/aube/pull/522))

## [1.9.0](https://github.com/jdx/aube/compare/v1.8.0...v1.9.0) - 2026-05-05

### Added

- *(config)* store aube settings outside npmrc ([#517](https://github.com/jdx/aube/pull/517))
- *(run)* forward inspect flags to node targets ([#515](https://github.com/jdx/aube/pull/515))
- *(workspace)* preserve comments in workspace yaml edits via yamlpatch ([#511](https://github.com/jdx/aube/pull/511))

### Fixed

- *(deploy)* bundle workspace siblings and file: deps; add --no-prod ([#507](https://github.com/jdx/aube/pull/507))

### Other

- refresh benchmarks for v1.8.0 ([#508](https://github.com/jdx/aube/pull/508))

## [1.8.0](https://github.com/jdx/aube/compare/v1.7.0...v1.8.0) - 2026-05-03

### Added

- *(progress)* redesign install progress UI ([#501](https://github.com/jdx/aube/pull/501))
- *(run)* prefer local bins for run and dlx ([#502](https://github.com/jdx/aube/pull/502))
- *(codes)* introduce ERR_AUBE_/WARN_AUBE_ codes, exit codes, dep chains ([#492](https://github.com/jdx/aube/pull/492))

### Fixed

- *(cli)* why/list/query work from a workspace subpackage ([#504](https://github.com/jdx/aube/pull/504))
- *(install)* handle workspace scripts and pnpm aliases ([#500](https://github.com/jdx/aube/pull/500))
- *(add)* auto-detect local-path specs instead of hitting the registry ([#499](https://github.com/jdx/aube/pull/499))

### Other

- *(cli)* bucket per-command --help by moving cross-cutting flags off global ([#505](https://github.com/jdx/aube/pull/505))
- refresh benchmarks for v1.7.0 ([#490](https://github.com/jdx/aube/pull/490))

## [1.7.0](https://github.com/jdx/aube/compare/v1.6.2...v1.7.0) - 2026-05-03

### Added

- *(cli)* support link: and file: specs in aube add ([#487](https://github.com/jdx/aube/pull/487))
- *(cli)* support yaml-only workspace roots in list/run/install/query/why ([#486](https://github.com/jdx/aube/pull/486))
- *(cli)* support git specs in aube add ([#483](https://github.com/jdx/aube/pull/483))
- *(cli)* rewrite manifest specifier on update without --latest ([#479](https://github.com/jdx/aube/pull/479))
- *(cli)* aube rebuild <pkg> targets a specific package ([#477](https://github.com/jdx/aube/pull/477))
- *(install)* persist unreviewed-builds warning across repeat installs ([#476](https://github.com/jdx/aube/pull/476))
- *(cli)* warn when aube update --depth is set ([#473](https://github.com/jdx/aube/pull/473))

### Fixed

- *(cli)* wrap doc comments so -h help stays one line per flag ([#478](https://github.com/jdx/aube/pull/478))
- *(install)* allow workspace members without `version` field ([#480](https://github.com/jdx/aube/pull/480))
- *(resolver)* resolve nested link:/file: deps from local parents and overrides ([#470](https://github.com/jdx/aube/pull/470))
- *(lockfile)* parse bare user/repo as github shorthand ([#472](https://github.com/jdx/aube/pull/472))

### Other

- refresh benchmarks for v1.6.2 ([#474](https://github.com/jdx/aube/pull/474))
- streaming sha512, parallel cas, tls prewarm, fetch reorder ([#469](https://github.com/jdx/aube/pull/469))
- refresh benchmarks for v1.6.2 ([#467](https://github.com/jdx/aube/pull/467))

## [1.6.2](https://github.com/jdx/aube/compare/v1.6.1...v1.6.2) - 2026-05-01

### Added

- *(cli)* check engines.{aube,pnpm} and workspace per-project engines ([#458](https://github.com/jdx/aube/pull/458))

## [1.6.1](https://github.com/jdx/aube/compare/v1.6.0...v1.6.1) - 2026-05-01

### Other

- refresh benchmarks for v1.5.2 ([#459](https://github.com/jdx/aube/pull/459))

## [1.6.0](https://github.com/jdx/aube/compare/v1.5.1...v1.6.0) - 2026-05-01

### Added

- *(cli)* aube update parses <pkg>@<spec> args + accepts indirect deps ([#446](https://github.com/jdx/aube/pull/446))
- *(cli)* add generic --config.<key>=<value> flags ([#447](https://github.com/jdx/aube/pull/447))
- *(cli)* emit pnpm's verbatim error for empty --allow-build values ([#444](https://github.com/jdx/aube/pull/444))
- *(pnpmfile)* emit ctx.log records as pnpm:hook ndjson on stdout ([#440](https://github.com/jdx/aube/pull/440))
- *(cli)* add --pnpmfile and --global-pnpmfile flags ([#439](https://github.com/jdx/aube/pull/439))
- *(cli)* add --lockfile-dir / lockfileDir setting ([#431](https://github.com/jdx/aube/pull/431))
- *(cli)* add --fetch-timeout / --fetch-retries / retry backoff flags ([#436](https://github.com/jdx/aube/pull/436))
- *(pnpmfile)* wire hooks into update; add preResolution hook ([#423](https://github.com/jdx/aube/pull/423))
- --save-catalog, workspace:* parsing, and sharedWorkspaceLockfile=false ([#418](https://github.com/jdx/aube/pull/418))
- *(cli)* aube add bootstraps package.json + 10 misc.ts ports ([#417](https://github.com/jdx/aube/pull/417))

### Fixed

- *(cli)* honor AUBE_VIRTUAL_STORE_DIR env var + port 5 more pnpm/misc tests ([#456](https://github.com/jdx/aube/pull/456))
- *(cli)* aube update --latest preserves higher-than-latest prerelease pins ([#445](https://github.com/jdx/aube/pull/445))
- *(cli)* reject `.` as a foreign --lockfile-dir importer; correct docs ([#442](https://github.com/jdx/aube/pull/442))
- *(scripts)* close 3 lifecycle parity gaps with pnpm ([#421](https://github.com/jdx/aube/pull/421))
- *(cli)* honor full gitignore semantics in pack/publish ([#411](https://github.com/jdx/aube/pull/411))
- *(dlx)* pick .cmd shim on Windows so bin runs without --shell-mode ([#401](https://github.com/jdx/aube/pull/401))
- *(install)* fetch hosted git deps over https, not ssh ([#394](https://github.com/jdx/aube/pull/394))

### Other

- *(cli)* port pnpm monorepo filter tests + wire --fail-if-no-match ([#457](https://github.com/jdx/aube/pull/457))
- cache hot-path work across install, resolver, and registry ([#453](https://github.com/jdx/aube/pull/453))
- refresh benchmarks for v1.5.2 ([#452](https://github.com/jdx/aube/pull/452))
- dedupe and cache hot-path work in install and resolver ([#449](https://github.com/jdx/aube/pull/449))
- refresh benchmarks for v1.5.2 ([#448](https://github.com/jdx/aube/pull/448))
- *(install)* port four allowBuilds review tests from pnpm lifecycleScripts.ts ([#441](https://github.com/jdx/aube/pull/441))
- *(install)* port pnpm/test/update.ts (13/22) ([#438](https://github.com/jdx/aube/pull/438))
- refresh benchmarks for v1.5.1 ([#426](https://github.com/jdx/aube/pull/426))
- release v1.5.2 ([#389](https://github.com/jdx/aube/pull/389))
- *(resolver)* add bundled metadata primer ([#397](https://github.com/jdx/aube/pull/397))
- thank Namespace for GitHub Actions runner support ([#412](https://github.com/jdx/aube/pull/412))
- refresh benchmarks for v1.5.1 ([#392](https://github.com/jdx/aube/pull/392))

## [1.5.2](https://github.com/jdx/aube/compare/v1.5.1...v1.5.2) - 2026-04-30

### Fixed

- *(cli)* honor full gitignore semantics in pack/publish ([#411](https://github.com/jdx/aube/pull/411))
- *(dlx)* pick .cmd shim on Windows so bin runs without --shell-mode ([#401](https://github.com/jdx/aube/pull/401))
- *(install)* fetch hosted git deps over https, not ssh ([#394](https://github.com/jdx/aube/pull/394))

### Other

- *(resolver)* add bundled metadata primer ([#397](https://github.com/jdx/aube/pull/397))
- thank Namespace for GitHub Actions runner support ([#412](https://github.com/jdx/aube/pull/412))
- refresh benchmarks for v1.5.1 ([#392](https://github.com/jdx/aube/pull/392))

## [1.5.0](https://github.com/jdx/aube/compare/v1.4.0...v1.5.0) - 2026-04-29

### Added

- *(cli)* add dependency graph query command ([#380](https://github.com/jdx/aube/pull/380))

### Fixed

- *(cli,linker,lockfile)* patch-commit destination, CRLF patches, npm-alias catalog ([#384](https://github.com/jdx/aube/pull/384))
- *(workspace)* default-write aube-workspace.yaml instead of pnpm-workspace.yaml ([#382](https://github.com/jdx/aube/pull/382))
- *(resolver)* bound resolved package stream ([#377](https://github.com/jdx/aube/pull/377))

### Other

- *(bench)* add install phase timings ([#381](https://github.com/jdx/aube/pull/381))

## [1.4.0](https://github.com/jdx/aube/compare/v1.3.0...v1.4.0) - 2026-04-28

### Added

- *(audit)* support update fix mode ([#363](https://github.com/jdx/aube/pull/363))
- *(install)* adopt pnpm 11 allowBuilds reviews ([#364](https://github.com/jdx/aube/pull/364))
- *(pnpmfile)* support esm pnpmfiles ([#362](https://github.com/jdx/aube/pull/362))
- *(scripts)* enforce build jails on linux ([#350](https://github.com/jdx/aube/pull/350))

### Fixed

- *(npm)* preserve extensionless bin shims ([#369](https://github.com/jdx/aube/pull/369))
- roundup of critical/high audit findings ([#361](https://github.com/jdx/aube/pull/361))
- *(resolver)* exclude provenance churn packages ([#360](https://github.com/jdx/aube/pull/360))
- *(linker)* link workspace bins into dependent packages ([#353](https://github.com/jdx/aube/pull/353))
- *(packaging)* include README on published aube crate ([#349](https://github.com/jdx/aube/pull/349))

### Other

- warn about npm install caveats ([#368](https://github.com/jdx/aube/pull/368))

## [1.3.0](https://github.com/jdx/aube/compare/v1.2.1...v1.3.0) - 2026-04-27

### Added

- *(config)* add settings discovery ([#347](https://github.com/jdx/aube/pull/347))
- *(security)* enforce trustPolicy by default, add paranoid bundle, security docs ([#333](https://github.com/jdx/aube/pull/333))
- *(scripts)* add jailed dependency builds ([#306](https://github.com/jdx/aube/pull/306))

### Fixed

- *(resolver)* accept abbreviated git commit SHAs in user specs ([#346](https://github.com/jdx/aube/pull/346))
- *(lockfile)* preserve package and bun lock compatibility ([#339](https://github.com/jdx/aube/pull/339))
- *(registry)* surface retry warnings and cap timeout retries at 1 ([#331](https://github.com/jdx/aube/pull/331))
- bun.lock parity for workspaces, platforms, and locked versions ([#327](https://github.com/jdx/aube/pull/327))

### Other

- *(add)* drop redundant pre-install resolve, use FrozenMode::Fix ([#348](https://github.com/jdx/aube/pull/348))
- *(install)* skip unused dep bin links ([#343](https://github.com/jdx/aube/pull/343))
- *(deps)* replace serde_yaml with yaml_serde ([#340](https://github.com/jdx/aube/pull/340))

## [1.2.1](https://github.com/jdx/aube/compare/v1.2.0...v1.2.1) - 2026-04-26

### Fixed

- *(add)* preserve package manifest field order ([#315](https://github.com/jdx/aube/pull/315))

### Other

- *(resolver)* avoid full packuments for aged metadata ([#314](https://github.com/jdx/aube/pull/314))

## [1.2.0](https://github.com/jdx/aube/compare/v1.1.0...v1.2.0) - 2026-04-25

### Added

- *(cli)* mise-style --version + scope update notifier to version commands ([#301](https://github.com/jdx/aube/pull/301))
- *(cli)* add short command aliases ([#299](https://github.com/jdx/aube/pull/299))

### Fixed

- support git url specs in dlx and parser ([#295](https://github.com/jdx/aube/pull/295))
- *(install)* link bins with mixed metadata ([#300](https://github.com/jdx/aube/pull/300))
- cross-platform install correctness pass ([#293](https://github.com/jdx/aube/pull/293))
- *(install)* restore missing lockfile from install state ([#289](https://github.com/jdx/aube/pull/289))

### Security

- cve-class hardening across linker, registry, resolver, install ([#296](https://github.com/jdx/aube/pull/296))

## [1.1.0](https://github.com/jdx/aube/compare/v1.0.0...v1.1.0) - 2026-04-24

### Added

- *(resolver)* support pnpm `&path:/<sub>` git dep selector ([#273](https://github.com/jdx/aube/pull/273))
- *(install)* support global approve-builds ([#274](https://github.com/jdx/aube/pull/274))
- *(scripts)* run pack/publish/version lifecycle hooks ([#262](https://github.com/jdx/aube/pull/262))

### Fixed

- *(store)* speed up cold installs ([#267](https://github.com/jdx/aube/pull/267))
- *(linker)* strip windows verbatim prefix before diffing bin-shim paths ([#275](https://github.com/jdx/aube/pull/275))
- *(publish)* report post-hook name/version in PublishOutcome ([#272](https://github.com/jdx/aube/pull/272))
- *(global)* strip Windows \\?\\ verbatim prefix from canonicalized install dir ([#243](https://github.com/jdx/aube/pull/243))

### Other

- *(install)* split warm freshness state ([#271](https://github.com/jdx/aube/pull/271))
- avoid duplicate warm state reads ([#266](https://github.com/jdx/aube/pull/266))
- use warm path in frozen mode ([#264](https://github.com/jdx/aube/pull/264))
- always shim self-bin so CI artifact round-trips work ([#259](https://github.com/jdx/aube/pull/259))
- dedup pass + registry/store perf wave ([#254](https://github.com/jdx/aube/pull/254))
- resolve catalog: in overrides + honor override-rewritten importer specs ([#249](https://github.com/jdx/aube/pull/249))
- shared helpers + migrate hardcoded sites ([#245](https://github.com/jdx/aube/pull/245))

## [1.0.0](https://github.com/jdx/aube/compare/v1.0.0-beta.12...v1.0.0) - 2026-04-23

### Other

- split lib.rs into focused modules ([#235](https://github.com/jdx/aube/pull/235))
- split mod.rs into bin_linking/git_prepare/lifecycle submodules ([#237](https://github.com/jdx/aube/pull/237))
- *(delta)* invalidate changed no-gvs subtrees ([#233](https://github.com/jdx/aube/pull/233))
- link importer's own bin into node_modules/.bin ([#230](https://github.com/jdx/aube/pull/230))
- windows install correctness + workspace filter fixes ([#229](https://github.com/jdx/aube/pull/229))
- *(pack)* drop CHANGELOG from always-included files ([#227](https://github.com/jdx/aube/pull/227))
- *(install)* show transfer rate + elapsed timer in progress bars ([#225](https://github.com/jdx/aube/pull/225))
- speed up babylon warm reinstalls ([#224](https://github.com/jdx/aube/pull/224))
- *(install)* fix node-gyp bootstrap walkup causing bats parallel hang ([#220](https://github.com/jdx/aube/pull/220))

## [1.0.0-beta.12](https://github.com/jdx/aube/compare/v1.0.0-beta.11...v1.0.0-beta.12) - 2026-04-22

### Other

- anchor aube install at workspace root from member subdir ([#217](https://github.com/jdx/aube/pull/217))
- apply dependency policy in add/remove/update/dedupe resolver ([#218](https://github.com/jdx/aube/pull/218))
- compare packageManagerStrictVersion against user-facing version ([#216](https://github.com/jdx/aube/pull/216))
- anchor auto-install freshness check at workspace root ([#215](https://github.com/jdx/aube/pull/215))
- make packageManagerStrict a tri-state, default warn ([#213](https://github.com/jdx/aube/pull/213))
- append -DEBUG to version on non-release builds ([#212](https://github.com/jdx/aube/pull/212))
- include integrity in package index cache key ([#209](https://github.com/jdx/aube/pull/209))
- bootstrap node-gyp when absent from PATH ([#210](https://github.com/jdx/aube/pull/210))
- cross-crate dedup pass ([#208](https://github.com/jdx/aube/pull/208))
- enrich NoMatch error with importer, chain, available versions ([#205](https://github.com/jdx/aube/pull/205))
- raise RLIMIT_NOFILE soft limit at startup ([#207](https://github.com/jdx/aube/pull/207))
- cross-crate security hardening ([#202](https://github.com/jdx/aube/pull/202))
- *(filter)* keep root importer deps in workspace selects ([#199](https://github.com/jdx/aube/pull/199))
- cross-crate correctness and security fixes ([#196](https://github.com/jdx/aube/pull/196))

## [1.0.0-beta.11](https://github.com/jdx/aube/compare/v1.0.0-beta.10...v1.0.0-beta.11) - 2026-04-21

### Other

- recognize package.json#workspaces as a workspace-root marker ([#194](https://github.com/jdx/aube/pull/194))
- verify warm-path deps from install state ([#188](https://github.com/jdx/aube/pull/188))
- warm-install speedup ([#177](https://github.com/jdx/aube/pull/177))
- short-circuit bin linking on packages with no bin metadata ([#192](https://github.com/jdx/aube/pull/192))
- warn instead of erroring on packageManager mismatch for run ([#191](https://github.com/jdx/aube/pull/191))
- skip pnpm v9 virtual importers in workspace link passes ([#190](https://github.com/jdx/aube/pull/190))

## [1.0.0-beta.10](https://github.com/jdx/aube/compare/v1.0.0-beta.9...v1.0.0-beta.10) - 2026-04-21

### Fixed

- pnpm-workspace.yaml overrides/patches, npm: alias overrides, cross-platform pnpm-lock ([#175](https://github.com/jdx/aube/pull/175))
- close remaining audit findings across registry, store, and linker ([#164](https://github.com/jdx/aube/pull/164))

### Other

- honor pnpm-workspace.yaml supportedArchitectures, ignoredOptionalDependencies, pnpmfilePath ([#181](https://github.com/jdx/aube/pull/181))
- hint at `aube deprecations --transitive` when transitives exist ([#183](https://github.com/jdx/aube/pull/183))
- support $name references in overrides ([#180](https://github.com/jdx/aube/pull/180))
- scope deprecation warnings + add `aube deprecations` ([#170](https://github.com/jdx/aube/pull/170))
- read top-level trustedDependencies as allow-source ([#172](https://github.com/jdx/aube/pull/172))
- collapse install bool bags into enums, FxHashMap in resolver ([#165](https://github.com/jdx/aube/pull/165))
- render parse errors with miette source span ([#166](https://github.com/jdx/aube/pull/166))

## [1.0.0-beta.9](https://github.com/jdx/aube/compare/v1.0.0-beta.8...v1.0.0-beta.9) - 2026-04-20

### Other

- reject path-traversing bin names and targets ([#162](https://github.com/jdx/aube/pull/162))
- wipe node_modules when global virtual store toggles ([#160](https://github.com/jdx/aube/pull/160))
- render package.json parse errors with miette source span ([#157](https://github.com/jdx/aube/pull/157))
- *(config)* add --local shortcut for --location project ([#161](https://github.com/jdx/aube/pull/161))
- silence peer-dep mismatches by default (bun parity) ([#158](https://github.com/jdx/aube/pull/158))
- *(troubleshooting)* lead with disable-gvs as first step ([#156](https://github.com/jdx/aube/pull/156))
- short-circuit warm path when install-state matches ([#127](https://github.com/jdx/aube/pull/127))
- create scoped bin shim parents ([#149](https://github.com/jdx/aube/pull/149))
- emit colored stderr under CI even when not a TTY ([#146](https://github.com/jdx/aube/pull/146))

## [1.0.0-beta.8](https://github.com/jdx/aube/compare/v1.0.0-beta.7...v1.0.0-beta.8) - 2026-04-20

### Other

- rewrite gvs auto-disable warning in plain English ([#140](https://github.com/jdx/aube/pull/140))
- default to ~/.local/share/aube/store per XDG spec ([#129](https://github.com/jdx/aube/pull/129))

## [1.0.0-beta.7](https://github.com/jdx/aube/compare/v1.0.0-beta.6...v1.0.0-beta.7) - 2026-04-19

### Other

- write per-dep .bin for transitive lifecycle-script bins ([#122](https://github.com/jdx/aube/pull/122))
- make workspace warm installs incremental ([#110](https://github.com/jdx/aube/pull/110))
- byte-identical pnpm-lock.yaml / bun.lock on re-emit ([#107](https://github.com/jdx/aube/pull/107))
- drop webpack and rollup from gvs auto-disable defaults ([#117](https://github.com/jdx/aube/pull/117))
- registry + install: tolerate napi-rs packuments and warn on ignored builds ([#113](https://github.com/jdx/aube/pull/113))
- include bun.lock in --lockfile removal set ([#105](https://github.com/jdx/aube/pull/105))
- fix --version / -V on aubr and aubx multicall shims ([#106](https://github.com/jdx/aube/pull/106))

## [1.0.0-beta.6](https://github.com/jdx/aube/compare/v1.0.0-beta.5...v1.0.0-beta.6) - 2026-04-19

### Other

- widen disableGlobalVirtualStoreForPackages default list ([#101](https://github.com/jdx/aube/pull/101))
- widen aube-lock.yaml to every common platform ([#94](https://github.com/jdx/aube/pull/94))
- split into frozen/settings/side_effects_cache submodules ([#88](https://github.com/jdx/aube/pull/88))
- *(progress)* split ci-mode state into own module ([#87](https://github.com/jdx/aube/pull/87))
- move install state to node_modules/.aube-state ([#80](https://github.com/jdx/aube/pull/80))
- Fix two aube install issues on real RN monorepos ([#82](https://github.com/jdx/aube/pull/82))
- exit silently on ctrl-c at script picker ([#81](https://github.com/jdx/aube/pull/81))

## [1.0.0-beta.5](https://github.com/jdx/aube/compare/v1.0.0-beta.4...v1.0.0-beta.5) - 2026-04-19

### Other

- pluralize counted nouns in CLI output ([#70](https://github.com/jdx/aube/pull/70))
- use strum derives for Severity and NodeLinker ([#69](https://github.com/jdx/aube/pull/69))
- keep filtered workspace installs rooted ([#67](https://github.com/jdx/aube/pull/67))
- accept registry flag on install ([#63](https://github.com/jdx/aube/pull/63))
- add global gvs override ([#61](https://github.com/jdx/aube/pull/61))

## [1.0.0-beta.4](https://github.com/jdx/aube/compare/v1.0.0-beta.3...v1.0.0-beta.4) - 2026-04-19

### Other

- discover root catalogs via package.json workspaces field ([#56](https://github.com/jdx/aube/pull/56))

## [1.0.0-beta.3](https://github.com/jdx/aube/compare/v1.0.0-beta.2...v1.0.0-beta.3) - 2026-04-19

### Added

- *(cli)* support jsr: specifier protocol ([#19](https://github.com/jdx/aube/pull/19))

### Fixed

- *(dlx)* resolve bin from installed package when names differ ([#25](https://github.com/jdx/aube/pull/25))
- verifyDepsBeforeRun fires when node_modules is removed ([#23](https://github.com/jdx/aube/pull/23))

### Other

- discover from workspace root + package.json sources ([#44](https://github.com/jdx/aube/pull/44))
- AUBE_DEBUG/AUBE_LOG replace RUST_LOG for log control ([#43](https://github.com/jdx/aube/pull/43))
- preserve npm-alias as folder name on fresh resolve ([#37](https://github.com/jdx/aube/pull/37))
- *(npm)* resolve peer deps when installing from package-lock.json ([#35](https://github.com/jdx/aube/pull/35))
- clarify packageManagerStrict rejection message ([#40](https://github.com/jdx/aube/pull/40))
- swap CAS hash from SHA-512 to BLAKE3 ([#36](https://github.com/jdx/aube/pull/36))
- auto-disable global virtual store for packages known to break on it ([#32](https://github.com/jdx/aube/pull/32))
- *(npm)* support npm:<real>@<ver> aliases + fix dep_path tail ([#30](https://github.com/jdx/aube/pull/30))
- print "Already up to date" on a no-op install ([#17](https://github.com/jdx/aube/pull/17))

## [1.0.0-beta.2](https://github.com/jdx/aube/compare/v1.0.0-beta.1...v1.0.0-beta.2) - 2026-04-18

### Other

- update Cargo.toml dependencies
