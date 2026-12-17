# Verify installs

`aube verify` checks that an installed `node_modules` holds what the committed
lockfile says it should. It is meant for CI that restores `node_modules` from a
cache: anyone who can write that cache can change the code your build runs,
without touching the lockfile.

```sh
aube verify
```

```text
not verified: esbuild@0.25.0 (ran install scripts)
FAILED: semver@7.6.0: /work/app/node_modules/.aube/semver@7.6.0/node_modules/semver/index.js: content changed
93 verified, 1 not verified, 1 failed
```

It exits non-zero with `ERR_AUBE_VERIFY_FAILED` when anything fails. It does
not trust `node_modules`, the store or any cache: the references are
`aube-lock.yaml`, your `package.json` files and your build policy.

`aube verify` is not [`aube check`](/cli/check), which reports whether
installed packages can resolve their declared dependencies.

## What is checked

- Every file of every package matches its `filesFingerprint`.
- Every dependency link leads to the package the lockfile names, in the
  virtual store.
- No `node_modules` directory holds a package the lockfile does not put there,
  dot-named ones included.
- No package contains a symlink other than a dependency link.
- Every command in a `.bin/` runs a `bin` declared by a package that
  directory exposes (its owner, a dependency of its owner, or a package
  in the same `node_modules`), and generated command shims are unmodified. A
  command declared only by a package that is not verified, `link:` targets
  included, is itself reported as not verified.

Build tools that cache inside `node_modules` (`.cache`, `.vite`) add entries
the lockfile does not know, so run `aube verify` before the build. The
`.prisma` directory that an allowed `@prisma/client` generates is reported as
not verified.

Pass `--prod` or `--no-optional` if the install used them.

On Windows, aube links packages with directory junctions. Restore
`node_modules` with a tool that keeps them: Windows `tar.exe` archives a
junction as an empty directory, and the restored tree then fails
`aube verify`.

## What is not verified

These are listed as `not verified` and do not fail the command:

| Reason | Meaning |
| --- | --- |
| `no fingerprint in the lockfile` | Nothing to compare against. See below. |
| `ran install scripts` | Your [build policy](/package-manager/lifecycle-scripts) lets the package run scripts and its files differ from the tarball. |
| `patched` | `patchedDependencies` rewrites it. |
| `not from a registry` | `file:`, `link:`, `git:` and tarball URL dependencies. |

A package you allow to build can be changed without `aube verify` noticing.
Keep the allowlist short.

Also not covered: files outside `node_modules` (workspace packages are your
source), the contents of command wrappers on Windows, and downloaded Node.js
runtimes.

## Record fingerprints

Turn on `lockfileFileFingerprints` and commit the lockfile it produces:

```ini
# .npmrc
lockfile-file-fingerprints=true
```

```sh
aube verify --record
```

With the setting on, every install that may write `aube-lock.yaml` adds a
`filesFingerprint` to each registry package that has none. `aube verify
--record` does the same once, without an install, with or without the setting.

Recording downloads the tarball of each package that needs one, including
optional packages for other platforms, checks it against `integrity`, and
reads nothing from the store. An `--offline` install records nothing and warns
with `WARN_AUBE_FILES_FINGERPRINT_SKIPPED`. The first run on a large project is therefore
slow and bandwidth-heavy; later runs fetch only new packages. A project using a
different lockfile format has to [switch to `aube-lock.yaml`](/package-manager/lockfiles)
first.

Older aube releases drop `filesFingerprint` when they rewrite the lockfile, so
keep everyone who writes it on a release that has `aube verify`. With
`sharedWorkspaceLockfile=false`, only the root lockfile is recorded and
checked.

If the install took `--lockfile-dir` on the command line, give `verify` the
same directory with `--config.lockfile-dir=<dir>`.

A recorded fingerprint is kept for as long as the package's `integrity` stays
the same. If a downloaded tarball matches `integrity` but not the recorded
fingerprint, the install fails with `ERR_AUBE_FILES_FINGERPRINT_MISMATCH`.

Fingerprints are not recorded while store compression (`AUBE_COMPRESS_STORE`)
is on, because it can store different bytes than the tarball holds.

## Lockfile format

```yaml
packages:
  esbuild@0.25.0:
    resolution: {integrity: sha512-...}
    filesFingerprint: blake3-21a993b4...
    hasInstallScript: true
    executableFiles:
      - install.sh
```

`hasInstallScript` marks a package with a `preinstall`, `install` or
`postinstall` script, or a root `binding.gyp`. `executableFiles` lists the
executable files that are not declared commands. Windows keeps no executable
bit on disk, so `aube verify` takes it from this list there.

Files with the same bytes share one file in the store, and installs can pass
its executable bit to every copy: a hardlink shares it, and copies and clones
take their mode from it. `aube verify` accepts an extra executable bit on a
file that is a hardlink of a package's command, or whose bytes match an
executable file of a verified package. A store last used with hardlinks by
another project can still pass a bit that nothing in this project explains.
To clear it, delete `node_modules`, the store and, with the
[global virtual store](/package-manager/global-virtual-store) on, its
packages, then install again; emptying the store alone leaves the installed
files as they are.

`filesFingerprint` is computed as follows:

1. List every file of the extracted package: its path relative to the package
   root with `/` separators, the lowercase hex BLAKE3 of its bytes, and whether
   any executable bit is set. Directories are not listed. Paths under a
   `node_modules/.bin/` directory are left out.
2. A file that `package.json` declares in `bin`, or that sits under
   `directories.bin`, counts as executable, because linking the command sets
   the bit. The same applies to the `package.json` of each bundled package, a
   directory directly inside a `node_modules/`.
3. Sort by path, byte-wise.
4. For each file, feed the path, one NUL byte, the 64 hex characters, then
   `0x01` if executable or `0x00` if not, into one BLAKE3 hasher.
5. The value is `blake3-` followed by the hex digest.

## Embedding

Hosts using the [Rust API](/embedding/rust) call `aube::embed::verify`, which
returns a `VerifyReport`, and `aube::embed::record_file_fingerprints`. A host can
turn recording on for its installs with a `lockfileFileFingerprints` default in
`aube::embed::initialize`. A host that binds
command shims to its own Node with `EmbedderRuntime::bind_bins_to` passes the
same path as `VerifyOptions::bins_node`.
