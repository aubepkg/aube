---
description: Add, remove, inspect, update, deduplicate, and prune dependencies with aube.
---

# Manage dependencies

Use `add`, `remove`, `update`, `dedupe`, and `prune` to change a project's
dependency graph.

## Add

```sh
aube add react
aube add -D vitest
aube add -O fsevents
aube add -E typescript
aube add --save-peer react
aube add -g cowsay
```

`add` writes to the correct dependency section, updates the lockfile, fetches
packages into the store, and relinks `node_modules`.

Dependency specifiers can use npm aliases, ranges, dist-tags, workspace
protocols, JSR packages, local directories, tarballs, git URLs, and direct
tarball URLs:

```sh
aube add react@latest
aube add alias-name@npm:actual-name@^1
aube add jsr:@std/collections@^1.0.0
aube add '@acme/ui@workspace:*'
aube add file:../local-package
aube add link:../linked-package
aube add https://registry.example.test/pkg/-/pkg-1.0.0.tgz
```

`jsr:@scope/name` specifiers resolve against JSR's npm-compat endpoint at
<https://npm.jsr.io>. aube registers the `@jsr` scope for you, so no
`.npmrc` setup is needed — the install fetches the package under its
compat name (`@jsr/<scope>__<name>`) and writes `jsr:<range>` back to
`package.json`.

## Global packages

```sh
aube add -g eslint prettier
aube ls -g
aube update -g
aube remove -g eslint
```

Each package passed to `add -g` gets its own isolated install, so the example
removes `eslint` and leaves `prettier` in place. Use a comma-separated list to
put packages in one shared install, for example when one is a peer dependency
of another:

```sh
aube add -g eslint,prettier
```

A comma that follows a path, URL, or git `#` ref is read as part of that
argument, so put such a spec last in a comma-separated list.

Packages that share an install are replaced and removed as a whole:
`aube add -g eslint` or `aube remove -g eslint` also removes `prettier`.
`aube update -g` keeps them all.

Before this behavior, aube put all packages from one `add -g` command into a
shared install, even when separated by spaces. To split such an install, run
`add -g` again with all of its packages.

## Inspect before changing

```sh
aube outdated
aube why react
aube list --depth 0
aube diff --diff=react
```

Use `outdated` to compare installed and available versions, and `why` to find
which dependency introduced a package. In a workspace, add
`--filter @acme/app` to scope a supported command.

`diff` shows what changed in a package's published files between the installed
version and the newest one that `package.json` and `minimumReleaseAge` allow.
Name a version, as in `--diff=react@19`, to compare with that one instead. See
[Reviewing an update before installing it](/security#reviewing-an-update-before-installing-it).

## Remove

```sh
aube remove react
aube remove -g cowsay
```

`remove` updates the manifest and relinks the install.

## Update

```sh
aube update
aube update react
aube update --latest react
```

`--latest` updates past the current manifest range and rewrites the manifest
specifier to the resolved version.

`aube update --interactive` (`-i`) lists every dependency with a newer version
and lets you choose, per package, between staying put, the newest version its
range allows, and the registry's `latest`:

```
Choose which dependencies to update in my-app
              Current     Range      Latest
 > chalk      [•] ^4.1.2             [ ] ^6.0.0
   is-number  [•] ^6.0.0             [ ] ^7.0.0
   ms         [ ] 2.0.0   [•] 2.1.3
   semver     [ ] 7.5.0   [•] 7.8.5
↑/↓/k/j up/down • ←/→/h/l choose • / filter • enter confirm
```

The title names the project the picker is acting on: its `package.json` `name`,
or the directory name when `name` is absent. With `-r`, this tells you which
workspace package you are on.

The manifest keeps each specifier's shape: `^4.1.2` becomes `^6.0.0`, and an
exact pin such as `7.5.0` is offered the newest release its caret range allows,
then stays an exact pin (`7.8.5`).

## Dedupe

```sh
aube dedupe
aube dedupe --check
```

`dedupe` re-resolves the lockfile to collapse duplicate versions where ranges
allow it. `--check` exits non-zero when the lockfile would change.

## Prune

```sh
aube prune
aube prune --prod
aube prune --no-optional
```

`prune` removes extraneous packages from `node_modules`, including stale
virtual-store entries and dangling `.bin` links.

It reads the lockfile to decide what should remain installed, but it does not
modify `package.json` or the lockfile. Use `aube store prune` instead when you
want to clean unreferenced files from the global store printed by
`aube store path`.
