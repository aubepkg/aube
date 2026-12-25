---
description: Understand aube security defaults, build approvals, release-age and publishing-trust checks, integrity, and their limits.
---

# Security

aube applies checks while selecting, downloading, and building dependencies.
The protections have different boundaries: some fail the install, some warn,
and some require explicit configuration.

## Defaults at a glance

| Protection | Default | Boundary |
| --- | --- | --- |
| Dependency builds | Project allowlist plus built-in trusted packages | Explicit denies win; root scripts run normally |
| Publishing trust | `no-downgrade` | Checks evidence during resolution; locked versions and exceptions are trusted |
| New versions | 24-hour minimum age | Can fall back when no eligible version satisfies the range unless strict mode is enabled |
| Known malicious packages | Live OSV checks on fresh resolution | Network failure warns by default; unchanged installs skip live checks |
| Package reputation | Challenges new, unpopular, or similar names on add | Public npm packages; reviewed exceptions are supported |
| Exotic transitive sources | Blocked | Direct dependencies explicitly declared by the project are allowed |
| Build jail | Off | Optional native write/network restrictions on macOS and Linux; reads remain unrestricted |
| Vulnerability audit | Explicit `aube audit` | Separate from the malicious-package check |

YAML examples on this page belong in `aube-workspace.yaml` or an existing
`pnpm-workspace.yaml`. Review exceptions alongside your dependency changes.

To report a vulnerability, see the [security policy](https://github.com/aubepkg/aube/security/policy).

## The `paranoid` switch

The fastest way to enable the strict bundle is one line:

```yaml
paranoid: true
```

This forces every setting in the strict bundle on, regardless of how each is
configured individually:

- [`jailBuilds = true`](#jailed-lifecycle-scripts)
- [`trustPolicy = no-downgrade`](#trust-policy) (overrides explicit `off`)
- [`minimumReleaseAgeStrict = true`](#minimum-release-age) — turns the age
  gate into a hard fail instead of "fall back to the lowest satisfying
  version"
- [`strictStoreIntegrity = true`](/settings/#setting-strictstoreintegrity) —
  fail when a tarball ships without `dist.integrity` instead of warning
- [`strictDepBuilds = true`](/settings/#setting-strictdepbuilds) — fail the
  install when a dep has unreviewed build scripts instead of silently
  skipping them
- [`advisoryCheck = required`](#typosquat-and-impersonation-protection) —
  fail any live-API OSV check when OSV can't be reached, instead of warning
  and continuing

Use this bundle when you want these stricter failure rules together. It does
not enable a third-party scanner or live advisory checks on every unchanged
install, and it does not expand the jail's platform capabilities.

## Default-deny lifecycle scripts

Lifecycle scripts (`preinstall`, `install`, `postinstall`) run arbitrary code
when a package is installed, which makes them a common attack vector. aube
runs dependency lifecycle scripts only when project policy or its built-in
trusted-dependencies list allows them. An explicit deny overrides built-in
trust. Declare project approvals by package name:

```yaml
# aube-workspace.yaml
allowBuilds:
  esbuild: true
  sharp: true
```

Or interactively:

```sh
aube approve-builds
```

Root-package lifecycle scripts (your own project's) still run normally; only
dependency scripts need approval.

For a Git dependency that tracks a branch, approve the package and repository
URL rather than a resolved commit. The rule remains limited to that repository;
a package-name-only rule never approves Git-sourced code:

```yaml
allowBuilds:
  native-addon@git+https://github.com/acme/native-addon.git: true
```

Settings: [`allowBuilds`](/settings/#setting-allowbuilds). Install adds
unreviewed build packages to `aube-workspace.yaml` (or `pnpm-workspace.yaml`
if one already exists) as `false`; approving them flips the entry to `true`.

### Suspicious-script content sniff

Before suggesting `aube approve-builds`, aube checks each unreviewed dependency's `preinstall` / `install` /
`postinstall` script bodies and surfaces a
`WARN_AUBE_SUSPICIOUS_LIFECYCLE_SCRIPT` for any that match a known-dangerous
shape:

- `curl … | sh` / `wget … | bash` — fetch-and-pipe-to-shell.
- `eval(atob(…))` / `Function(atob(…))` / `eval(Buffer.from(…))` —
  base64-decode-then-evaluate, a common dropper shape.
- Reads of `~/.ssh`, `~/.aws`, `~/.npmrc`, `~/.config/gh` — credential files
  a lifecycle script has no business touching.
- `process.env.*TOKEN`, `*SECRET`, `*API_KEY`, etc. — secret-shaped env vars
  exfiltrated from CI.
- Discord webhooks, Telegram bot API, OAST collaborator hosts — known exfil
  channels.
- `http://1.2.3.4/…` bare-IP HTTP targets.

The sniff is **advisory** — it never blocks an install or write. The
`allowBuilds` allowlist remains the only gate on whether scripts actually
execute; the sniff just gives you more than `name@version` to judge by when
deciding whether to approve a build. `aube approve-builds` repeats the same
warnings inline next to each picker entry, and `aube ignored-builds` lists
them under each `name@version` line.

These patterns can produce false positives and do not detect every harmful
script. After reviewing a flagged package, use `aube approve-builds` to record
a package-specific approval. Keep `allowBuilds` as a map of names to booleans.

## Jailed lifecycle scripts

For an approved dependency, jailing restricts filesystem writes, network
access, and inherited environment variables. Filesystem reads remain unrestricted. On macOS aube wraps the script with
a Seatbelt profile; on Linux it applies Landlock and seccomp before exec. Both
deny network access and limit writes to package and jail-owned temporary
directories. On Windows the env is scrubbed and `HOME` is redirected to a
temporary directory.

```yaml
jailBuilds: true
```

Grant narrow exceptions per-package instead of disabling the jail wholesale:

```yaml
jailBuilds: true
jailBuildPermissions:
  sharp:
    env: [SHARP_DIST_BASE_URL]
    write: ["~/.cache/sharp"]
    network: true
```

Default: `false` today, planned to flip to `true` in the next major.

Full reference: [Jailed builds](/package-manager/jailed-builds).

## Trust policy

`trustPolicy = no-downgrade` blocks installs of a version that carries weaker
trust evidence than any earlier-published version of the same package. aube
recognizes three tiers of evidence, strongest first, and only counts the
structured metadata shapes npm emits after registry-side checks:

1. **npm staged publish approval** — package metadata carries an
   `_npmUser.approver` field from the registry-side approval flow.
2. **npm trusted-publisher** — package was published via OIDC from a trusted
   CI provider (`_npmUser.trustedPublisher.id`) and
   also carries Sigstore provenance; without the attestation the publisher flag
   is just metadata.
3. **Sigstore provenance** — package was published with `npm publish
   --provenance` (`dist.attestations.provenance.predicateType` with an SLSA
   provenance URI).

Moving from staged publish approval to a trusted publisher with provenance is
not a downgrade: staged publishing needs a human to approve every release, so
maintainers who automate releases have to switch to trusted publishing. Any
other drop in tier still fails.

This install-time policy validates the registry metadata shape; it does not
cryptographically verify the attached attestation bundle.

The policy runs when aube resolves a package version. Versions already present
in the active lockfile are trusted, so frozen and repeat installs do not
re-fetch publishing evidence for packages the project has already accepted.

A trust downgrade may indicate a supply-chain incident: publisher account
takeover, repository tampering, or a malicious co-maintainer publishing
without the original CI flow.

```yaml
trustPolicy: no-downgrade
```

Exempt specific packages or versions when needed:

```yaml
trustPolicyExclude:
  - "@vendor/legacy-pkg"       # every version of one package
  - "old-thing@1.0.0"          # one exact version
  - "things@^1.0.0 || >=2 <3"  # union of semver ranges
  - "is-*"                     # name glob (globs take no version)
```

Version selectors are npm-style semver ranges.

Default: `no-downgrade`. Set `trustPolicy: off` to disable, or use
`trustPolicyExclude` for per-package opt-outs.

aube also ships a small built-in exclude list for well-known packages whose
maintainers legitimately publish provenance-inconsistent releases (e.g.
maintaining multiple major-version lines and backporting to older ones without
attestation), so common installs don't fail on a known-benign downgrade. Your
own `trustPolicyExclude` entries are added on top of these defaults.

See [Trust policy downgrades](/trust-policy-exceptions) for an investigation
checklist, guidance for reporting packaging failures upstream, and the
dynamically generated list of built-in exceptions.

Settings: [`trustPolicy`](/settings/#setting-trustpolicy),
[`trustPolicyExclude`](/settings/#setting-trustpolicyexclude),
[`trustPolicyIgnoreAfter`](/settings/#setting-trustpolicyignoreafter).

## Minimum release age

Wait a configurable period before installing newly published versions. This
24-hour release quarantine is intentionally separate from the longer
package-name quarantine used for slopsquatting protection.

```yaml
minimumReleaseAge: 4320  # 3 days
```

`minimumReleaseAgeStrict: true` fails the install when no version satisfies
the range; otherwise the resolver falls back to the lowest satisfying version
ignoring the cutoff for that pick only.

Default: `1440` (24 hours). Set `minimumReleaseAge: 0` to disable.

Settings: [`minimumReleaseAge`](/settings/#setting-minimumreleaseage),
[`minimumReleaseAgeExclude`](/settings/#setting-minimumreleaseageexclude),
[`minimumReleaseAgeStrict`](/settings/#setting-minimumreleaseagestrict).

## Typosquat and impersonation protection

`aube add` checks every package you name on the command line — and, after
resolution, every package version the add brings in that the lockfile didn't
already pin — against [OSV](https://osv.dev) for `MAL-*` malicious-package
advisories. `aube update` checks its full transitive closure the same way,
and so does any install where the resolver picks a version the lockfile
didn't already pin. When such a graph has more than 10 distinct public-npm
package/version pairs, aube first probes the OSV bloom filter and sends only
its hits to the live API, so an advisory published since the filter's last
refresh may not be caught yet; see
[`advisoryCheck`](/settings/#setting-advisorycheck). With
`advisoryCheck: required`, or with `advisoryCheckEveryInstall` while
`advisoryCheck` is not `off`, `aube add` checks the full transitive closure
live too. Plain reinstalls (where the lockfile was authoritative) skip
the live API for latency; two opt-in local backends cover that path — see
[Install-time OSV check](#install-time-osv-check) below.

Four signals, with different response levels:

**Known-malicious advisories.** aube batch-queries [OSV](https://osv.dev) for
`MAL-*` advisories on every name about to be added. A hit fails the install
with `ERR_AUBE_MALICIOUS_PACKAGE` and a link to the advisory. If
the OSV API can't be reached, the default (`advisoryCheck: on`) warns and
continues; `advisoryCheck: required` upgrades that to a fail-closed
`ERR_AUBE_ADVISORY_CHECK_FAILED` so CI can tell a network outage from a
confirmed-malicious advisory.

With the default `advisoryCheck: on`, `aube add`'s check of the package
versions it brings in after resolution runs while the new packages download
and, in the default isolated layout, are placed in the virtual store. Nothing
in `node_modules` that your code can reach changes until the verdict is in:
the top-level links, bins, dependency build scripts, the root `install`,
`postinstall` and `prepare` scripts and the lockfile all wait for it. A hit
stops the install with those left as they were. The root `preinstall` and
`pnpm:devPreinstall` scripts run before resolution, so before this check,
and a hit does not undo them. When aube gets to the verdict, it waits up to one more
second for OSV to answer, then warns and continues as it does when OSV can't
be reached. Once OSV has named a possible hit, aube waits for the rest of the
answer, and confirming a hit is never cut short. `advisoryCheck: required`,
and a configured `securityScanner`, wait for the full answer.

**Similar package name.** aube compares requested names with a monthly
snapshot of the 100,000 most-downloaded npm packages before contacting the
registry. The comparison is namespace-aware: unscoped packages are compared
only with unscoped packages, names within the same scope are compared by
basename, and names in different scopes are compared in full. This catches
lookalikes such as `lodahs` → `lodash`, `@babel/parserr` → `@babel/parser`,
and `@type/node` → `@types/node` without treating an intentional scoped fork
as an unscoped-package impersonation.

Interactive sessions show a “did you mean?” prompt. Non-interactive sessions
fail with `ERR_AUBE_SIMILAR_PACKAGE_NAME`. The popularity corpus contains
names only, is compressed into release binaries, and is generated from the
continuously updated ecosyste.ms npm registry index rather than an
infrequently published npm data package.

**Low download count.** A typosquat or impersonation has approximately zero
installs on day one regardless of how cleverly it's named, so a
download-count floor catches the long tail of squats that haven't been
reported yet. Below the threshold, aube prompts for confirmation:

```
aube add supabase-javascript

  ⚠ supabase-javascript looks suspicious:
    • 3 downloads last week (threshold: 1000)
  Continue adding supabase-javascript? [y/N]
```

In non-interactive contexts the prompt becomes a hard refusal with
`ERR_AUBE_LOW_DOWNLOAD_PACKAGE` unless `--allow-low-downloads` is passed.
Packages already present in the active lockfile are trusted for this
download-count check, regardless of which supported lockfile format the
project uses. Lockfile membership does not bypass the OSV check.

**New package name.** Before adding a direct dependency, aube reads npm's
`time.created` timestamp and challenges names registered within
`minimumPackageAge` (30 days by default). Interactive sessions require
confirmation; non-interactive sessions fail with
`ERR_AUBE_NEW_PACKAGE_NAME`. Packages already present in the active lockfile
and names matched by `allowedUnpopularPackages` are trusted.
Missing or unavailable creation-time metadata fails closed with
`ERR_AUBE_PACKAGE_AGE_CHECK_FAILED`.
`--allow-low-downloads` bypasses all three reputation challenges after the
package has been verified out of band.

```yaml
minimumPackageAge: 43200 # 30 days
```

**Private packages skip all four gates automatically.** Any package routed
through a non-`registry.npmjs.org` registry — whether by a scoped
override (`@myorg:registry=https://npm.internal.example/`) or by
replacing the default `registry=` URL outright — is exempted from
the OSV check and the reputation gates, because npmjs has no signal on
it. Workspace deps and git/local specs are also skipped.

For names that *do* route through public npmjs but are known-internal
(e.g. you publish a low-traffic helper under your own brand), list
them in `allowedUnpopularPackages` to skip all three reputation gates:

```yaml
advisoryCheck: on            # default; fail open on network error
lowDownloadThreshold: 1000   # weekly downloads, 0 disables
allowedUnpopularPackages:    # glob patterns; OSV check still runs
  - "@mycompany/*"
  - "internal-*"
```

Set `advisoryCheck: required` to fail closed when OSV can't be reached —
appropriate for hardened CI, included in `paranoid: true`. Set
`advisoryCheck: off` or `lowDownloadThreshold: 0` to disable either check
independently.

Settings: [`advisoryCheck`](/settings/#setting-advisorycheck),
[`lowDownloadThreshold`](/settings/#setting-lowdownloadthreshold),
[`allowedUnpopularPackages`](/settings/#setting-allowedunpopularpackages).

## Install-time OSV check

After resolution, aube chooses an OSV `MAL-*` check based on the operation
and configured policy:

| Install path | Backend | Setting |
| --- | --- | --- |
| Explicit `aube add` / `aube update` checks and transient `aube dlx` installs | Full live API | `advisoryCheck` (default `on`) |
| Ordinary fresh resolution, more than 10 public-npm package/version pairs | Bloom, then live confirmation of hits | `advisoryCheck: on` |
| Ordinary fresh resolution, 10 pairs or fewer | Full live API | `advisoryCheck: on` |
| Fresh resolution with `advisoryCheck: required` | Full live API | `advisoryCheck` |
| `advisoryCheckEveryInstall: true` | Full live API | `advisoryCheck` |
| Plain reinstall (lockfile authoritative) | Optional bloom prefilter | `advisoryBloomCheck` (default `off`) |
| Plain reinstall, bloom disabled | Optional local mirror | `advisoryCheckOnInstall` (default `off`) |
| Plain reinstall, both disabled | No check | — |

**Bloom prefilter** downloads a compact filter built from OSV's
malicious-package archive. The local cache is refreshed after 15 minutes;
upstream normally rebuilds it every 10 minutes. Aube verifies the filter's
SHA-256 against its manifest before using it. Probable hits are checked
against the live API for exact `(name, version)` confirmation; a negative
result avoids that API query. False positives only cause extra queries.

Large ordinary fresh-resolution installs use this prefilter by default,
including installs without a lockfile. If the filter cannot be refreshed
or validated, aube falls back to a live check of the full graph. Small
checks and explicit add/update checks or transient dlx installs remain live.
The dlx shortcut for an existing local binary does not install packages or
perform an advisory check. `advisoryBloomCheck`
continues to control the separate, optional check on lockfile-driven
reinstalls; its default remains `off`.

A bloom negative is only as current as the upstream snapshot plus the
local cache. A newly published advisory may not appear until a refresh.
Use `advisoryCheck: required` for full live checks that also fail on API
errors, or `advisoryCheckEveryInstall: true` to query every install live
under your chosen `advisoryCheck` failure policy.

**Local mirror** (`advisoryCheckOnInstall`) keeps the bulk zip from
`osv-vulnerabilities.storage.googleapis.com/npm/all.zip` (roughly tens of
MB) at `$XDG_CACHE_HOME/aube/osv/npm/`, lazily refreshed with an
ETag-conditional GET every 24 hours. Lookups are sub-millisecond, but the
index lags reality by up to ~24h — an advisory published in the last day
won't be in it unless a refresh happens to fall after it. Fresh-resolution
installs use the separate gate described above, so this 24-hour mirror
cache does not affect new picks.

Confirmed hits from any backend fail the install with the same
`ERR_AUBE_MALICIOUS_PACKAGE` exit.

```yaml
# Default: live API on add/update and dlx installs; bloom first for large fresh installs.
# Plain reinstalls skip OSV entirely.
advisoryCheck: on
advisoryBloomCheck: off
advisoryCheckOnInstall: off
advisoryCheckEveryInstall: false
```

```yaml
# Hardened CI: live API on every install, fail-closed on fetch errors.
advisoryCheck: required
advisoryCheckEveryInstall: true
```

```yaml
# Cheap always-on coverage: bloom prefilter covers plain reinstalls
# with a ~380 KB download; hits escalate to the live API.
advisoryCheck: on
advisoryBloomCheck: on
```

Both local backends share the same refresh-failure semantics:

- `on`: warn (`WARN_AUBE_OSV_BLOOM_REFRESH_FAILED` /
  `WARN_AUBE_OSV_MIRROR_REFRESH_FAILED`) and continue against the prior
  on-disk copy (or empty on first sync).
- `required`: refresh failures map to `ERR_AUBE_ADVISORY_CHECK_FAILED`. Use
  in hardened CI where a stale or unreachable index should block.

Settings:
[`advisoryCheck`](/settings/#setting-advisorycheck),
[`advisoryBloomCheck`](/settings/#setting-advisorybloomcheck),
[`advisoryCheckOnInstall`](/settings/#setting-advisorycheckoninstall),
[`advisoryCheckEveryInstall`](/settings/#setting-advisorycheckeveryinstall).

## Block exotic transitive dependencies

Reject transitive dependencies that resolve to `git+`, `file:`, or direct
tarball URLs — those skip the registry and its integrity verification. Direct
deps you pin yourself in `package.json` are still allowed.

```yaml
blockExoticSubdeps: true   # default
```

When one dependency genuinely has no registry release — a package the registry
no longer carries a safe version of, say — name it instead of turning the gate
off. Every other package in the graph stays protected:

```yaml
blockExoticSubdepsExclude:
  - xlsx
```

Entries are bare package names or `*` name globs (`@myorg/*`). A version
selector (`xlsx@^0.20`) is refused: an exotic dependency is identified by its
URL or path, so a semver range has nothing to match. Check where the package is
actually fetched from before listing it — the entry trusts whatever source the
graph names, including after a future update changes it.

Settings: [`blockExoticSubdeps`](/settings/#setting-blockexoticsubdeps),
[`blockExoticSubdepsExclude`](/settings/#setting-blockexoticsubdepsexclude).

## Tarball integrity

With integrity verification enabled, aube checks fetched registry tarballs
against their recorded integrity before importing them into the store. A
mismatch fails the install. Missing integrity metadata warns by default;
`strictStoreIntegrity: true` makes it an error. The lockfile preserves the
integrity value for later fetches.

The content-addressable store uses BLAKE3 to identify files. This is separate
from registry tarball integrity. Reflinks, hardlinks, and copies have different
write semantics, so content addressing is not a sandbox for arbitrary edits
to installed files. Use [`aube patch`](/cli/patch) to make reproducible changes
and [`aube store status`](/cli/store/status) to check cached file integrity.

## Auth tokens

Registry tokens are read from `.npmrc` (the npm convention) or environment
variables (`NPM_TOKEN`, `AUBE_AUTH_TOKEN`, etc.) and **never written to the
lockfile, tarball cache, or logs**. `aube login` and `aube logout` manage
tokens via the standard npm config file.

Inside jailed lifecycle scripts, common token env vars (`NPM_TOKEN`,
`NODE_AUTH_TOKEN`, `GITHUB_TOKEN`, `SSH_AUTH_SOCK`, `AWS_*`, etc.) are
scrubbed from the script environment unless explicitly granted via
`jailBuildPermissions`.

## Pluggable security scanner

`securityScanner` runs a
[Bun-compatible security scanner](https://bun.sh/docs/pm/security-scanner-api)
against the resolved install graph. Point the setting at the same npm
package you'd put in Bun's `bunfig.toml#install.security.scanner` and aube
loads it through a `node` bridge — the
[oven-sh template](https://github.com/oven-sh/security-scanner-template)
and [`@socketsecurity/bun-security-scanner`](https://github.com/SocketDev/bun-security-scanner)
both run unchanged.

```yaml
# aube-workspace.yaml
securityScanner: "@acme/bun-security-scanner"
```

The scanner fires post-resolve, sees the full transitive graph with
resolved versions, and **fails closed** on any scanner failure (missing
`node`, unresolvable module, timeout, etc.). Requires Node 22.6+. Set
`securityScanner: ""` to disable when bootstrapping.

Full reference: [Security scanner](/package-manager/security-scanner).

## Reviewing an update before installing it

```sh
aube diff --diff=react                                   # installed version -> the newest one package.json allows
aube diff --diff=react@18.2.0 --diff=react@18.3.1        # any two published versions
aube diff --diff=react@latest --diff-name-only           # only the names of the changed files
```

`aube diff` prints the changes between the two published tarballs as a
git-style patch. It never runs the package's scripts, and doesn't change
`package.json`, the lockfile, `node_modules` or the store that installs use.
Both tarballs are always downloaded, into a temporary directory, even when the
store already has them. Only the registry metadata cache in
[`cacheDir`](/settings/#setting-cachedir) is updated.

Downloaded tarballs are checked against the lockfile's or the registry's
integrity as in an install, so the same settings apply. The check is skipped
when [`verifyStoreIntegrity`](/settings/#setting-verifystoreintegrity) is off,
and a tarball with no published integrity is accepted unless
[`strictStoreIntegrity`](/settings/#setting-strictstoreintegrity) is on.

A bare name selects only a version that [`minimumReleaseAge`](#minimum-release-age)
allows too. Name the version, or a tag such as `latest`, to read a newer one.

Terminal escape sequences and other hidden characters in the package's files
and file names are printed as visible text, such as `\u{1b}`. A file can also
contain that text itself, so the `@@` line above the change names the lines
where characters were written out: `characters written out: -12 +12,3` means
line 12 of the old file and three lines from line 12 of the new one. On those
lines a backslash from the file is printed as `\\`.

Minified files are easy to miss in a patch. Lines are cut at 1,000 characters,
and binary files and files over 16 MiB or 1,000,000 lines are only named; a
note lists what was left out. Pass `--diff-text` to print everything.

## Auditing installed dependencies

```sh
aube audit                # report advisories at the configured severity (default: low)
aube audit --audit-level high
aube audit --fix          # write package.json overrides to patched versions
aube audit --json | jq    # machine-readable for CI
```

Same advisory data source as `npm audit` and `pnpm audit`; same response
schema.

Only registry packages are sent to the advisory endpoint. Workspace, `file:`,
`link:`, git, and tarball-URL dependencies are neither sent nor audited, so
their names are not sent. Registry dependencies, including private ones, are
sent by name. A tarball URL on your configured registry counts as a registry
package and is still audited, provided it follows the registry's standard
`<name>/-/<name>-<version>.tgz` layout for that package and version.

## Example strict policy

For a project that has reviewed its dependency builds and can use the jail:

```yaml
# aube-workspace.yaml
paranoid: true             # bundles jailBuilds, no-downgrade, strict gates
allowBuilds:
  esbuild: true
  sharp: true
  # ...whatever your project actually needs to build
```

`trustPolicy: no-downgrade` and `minimumReleaseAge: 1440` (24h) are already
default-on; `paranoid: true` adds the rest of the bundle on top. Pair this
with `aube audit` in CI so a newly disclosed CVE fails the build instead of
silently shipping.
