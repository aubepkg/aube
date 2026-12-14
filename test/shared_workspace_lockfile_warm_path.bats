#!/usr/bin/env bats
#
# Regression: under `sharedWorkspaceLockfile=false` the workspace root
# has no shared lockfile — each member owns its own. The install warm
# path anchored freshness on a single root lockfile, so it always read
# "no lockfile found" and fell through to the full resolve/fetch/delta
# pipeline on every `aube install` (and every `aube run` auto-install
# check). On a large monorepo that re-walks the whole graph and visibly
# re-links, even when nothing changed.
#
# The fix fingerprints each member's lockfile in the install state so
# the warm path can short-circuit, while still re-enumerating members so
# an added/removed/edited member correctly busts the warm path.
#
# The discriminator used throughout: the *fast path* prints a bare
# `✓ Already up to date`; the *full pipeline* (even on a no-op) prints
# `✓ Already up to date (N packages)`. So a bare message with no count
# proves the warm fast path engaged.
#
# bats file_tags=serial

# shellcheck disable=SC2034
BATS_NO_PARALLELIZE_WITHIN_FILE=1

setup() {
	load 'test_helper/common_setup'
	_common_setup
}

teardown() {
	_common_teardown
}

# Workspace with `sharedWorkspaceLockfile=false`: a leaf lib and a
# service that depends on both a registry package and the leaf lib via
# `workspace:*`.
#
# The root is config-only — a `pnpm-workspace.yaml` with no root
# `package.json`. pnpm (and aube) write no root lockfile for a
# non-project root even under sharedWorkspaceLockfile=false, so the warm
# path has only the per-member lockfiles to anchor on. That is exactly
# the case this guards: with no root lockfile to read, the pre-fix check
# always reported "no lockfile found" and re-ran the full pipeline. Using
# a config-only root keeps the regression reproducible regardless of
# whether a root *project* would have been given its own lockfile.
_setup_no_shared_workspace() {
	cat >pnpm-workspace.yaml <<-'YAML'
		packages:
		  - packages/*
		sharedWorkspaceLockfile: false
		trustPolicy: off
	YAML
	mkdir -p packages/lib-a
	cat >packages/lib-a/package.json <<-'JSON'
		{
		  "name": "@ws/lib-a",
		  "version": "1.0.0",
		  "dependencies": {
		    "is-number": "6.0.0"
		  }
		}
	JSON
	mkdir -p packages/service-name
	cat >packages/service-name/package.json <<-'JSON'
		{
		  "name": "service-name",
		  "version": "1.0.0",
		  "dependencies": {
		    "is-odd": "3.0.1",
		    "@ws/lib-a": "workspace:*"
		  }
		}
	JSON
}

@test "sharedWorkspaceLockfile=false: member install short-circuits on the warm path" {
	_setup_no_shared_workspace

	run aube install
	assert_success
	# Per-member layout: each member owns a lockfile, the root owns none.
	run test -e aube-lock.yaml
	assert_failure
	assert_file_exists packages/service-name/aube-lock.yaml
	assert_dir_exists node_modules/.aube-state

	local root_state_before
	root_state_before="$(cat node_modules/.aube-state/state.json)"

	cd packages/service-name
	run aube install
	assert_success
	cd ../..

	# Warm fast path: bare "Already up to date", no "(N packages)" count.
	assert_output --partial "Already up to date"
	refute_output --partial "up to date ("

	# The member never grows its own virtual store or install state —
	# the install resolved up to the workspace root.
	run test -d packages/service-name/node_modules/.aube
	assert_failure
	run test -e packages/service-name/node_modules/.aube-state
	assert_failure

	# A true no-op writes nothing: the root state is byte-identical.
	assert_equal "$(cat node_modules/.aube-state/state.json)" "$root_state_before"
}

@test "sharedWorkspaceLockfile=false: deleting a member node_modules relinks on the next root install" {
	_setup_no_shared_workspace

	run aube install
	assert_success
	assert_link_exists packages/service-name/node_modules/is-odd
	assert_link_exists packages/service-name/node_modules/@ws/lib-a

	# Wipe just the member's node_modules. The lockfile and install state
	# still claim it's installed, so the freshness check must notice the
	# member's direct symlinks vanished and relink — not report a bare
	# "Already up to date" while the member stays broken. Pre-fix the
	# state only tracked the *root* importer's entries, so a missing
	# member node_modules was invisible to the warm-path check.
	rm -rf packages/service-name/node_modules

	run aube install
	assert_success
	# A relink links packages, so the summary can't be "Already up to date".
	refute_output --partial "Already up to date"
	assert_link_exists packages/service-name/node_modules/is-odd
	assert_link_exists packages/service-name/node_modules/@ws/lib-a
}

@test "sharedWorkspaceLockfile=false: member install relinks its own deleted node_modules" {
	_setup_no_shared_workspace

	run aube install
	assert_success
	assert_link_exists packages/service-name/node_modules/is-odd
	assert_link_exists packages/service-name/node_modules/@ws/lib-a

	# The reported repro: from inside the member, delete its node_modules
	# and reinstall. The member resolves up to the parent root, which must
	# detect the missing member layout and relink it — including the
	# `workspace:*` sibling, which is the analogue of a virtual-store
	# sibling a dependency loads at runtime. Pre-fix this short-circuited
	# to "Already up to date" and left the member with no node_modules.
	rm -rf packages/service-name/node_modules
	cd packages/service-name
	run aube install
	assert_success
	cd ../..
	refute_output --partial "Already up to date"
	assert_link_exists packages/service-name/node_modules/is-odd
	assert_link_exists packages/service-name/node_modules/@ws/lib-a
}

@test "sharedWorkspaceLockfile=false: repeat root install short-circuits on the warm path" {
	_setup_no_shared_workspace

	run aube install
	assert_success
	local root_state_before
	root_state_before="$(cat node_modules/.aube-state/state.json)"

	run aube install
	assert_success
	assert_output --partial "Already up to date"
	refute_output --partial "up to date ("
	assert_equal "$(cat node_modules/.aube-state/state.json)" "$root_state_before"
}

@test "sharedWorkspaceLockfile=false: editing a member dependency busts the warm path" {
	_setup_no_shared_workspace

	run aube install
	assert_success

	# Add a new direct dep to a member. Before the edit, is-number is
	# only a transitive dep of is-odd (it lives in the virtual store,
	# not the member's own node_modules), so this link appearing proves
	# the install re-resolved instead of short-circuiting.
	cat >packages/service-name/package.json <<-'JSON'
		{
		  "name": "service-name",
		  "version": "1.0.0",
		  "dependencies": {
		    "is-odd": "3.0.1",
		    "is-number": "6.0.0",
		    "@ws/lib-a": "workspace:*"
		  }
		}
	JSON

	run aube install
	assert_success
	assert_link_exists packages/service-name/node_modules/is-number
}

@test "sharedWorkspaceLockfile=false: member lockfile drift busts the warm path when the root is itself a package" {
	# The workspace root is *itself a package* (it has its own
	# dependencies), so under sharedWorkspaceLockfile=false it carries its
	# own per-project lockfile. `active_lockfile` then resolves that root
	# lockfile, so the freshness check has a lockfile to read and — pre-fix
	# — stopped there, never consulting the per-member lockfiles. A member
	# lockfile could drift while the root lockfile stayed put, and the warm
	# path wrongly reported "Already up to date". The config-only-root tests
	# above can't catch this: with no root lockfile the member branch always
	# ran.
	cat >package.json <<-'JSON'
		{
		  "name": "ws-root",
		  "version": "1.0.0",
		  "dependencies": {
		    "is-odd": "3.0.1"
		  }
		}
	JSON
	cat >pnpm-workspace.yaml <<-'YAML'
		packages:
		  - packages/*
		sharedWorkspaceLockfile: false
		trustPolicy: off
	YAML
	mkdir -p packages/svc
	cat >packages/svc/package.json <<-'JSON'
		{
		  "name": "svc",
		  "version": "1.0.0",
		  "dependencies": {
		    "is-number": "6.0.0"
		  }
		}
	JSON

	run aube install
	assert_success
	# Precondition: the root *is* a package, so it owns its own lockfile —
	# this is the variant the per-member check used to skip.
	assert_file_exists aube-lock.yaml
	assert_file_exists packages/svc/aube-lock.yaml

	# Tamper with the member lockfile in place. No package.json changes and
	# no root-lockfile changes — only the member-lockfile freshness check
	# can notice this. A trailing comment keeps the file valid YAML.
	printf '\n# tampered\n' >>packages/svc/aube-lock.yaml

	run aube install
	assert_success
	# Warm path busted: the full pipeline ran (even as a no-op it prints the
	# "(N packages)" count), proving the member-lockfile drift was noticed.
	# Pre-fix this short-circuited on the unchanged root lockfile and printed
	# a bare "Already up to date" with no count.
	assert_output --partial "up to date ("
}

@test "sharedWorkspaceLockfile=false: adding a new member busts the warm path" {
	_setup_no_shared_workspace

	run aube install
	assert_success

	# A brand-new member is not in the recorded state and has no
	# lockfile yet. The warm path must re-enumerate members and notice
	# it, otherwise the new member never gets installed.
	mkdir -p packages/new-svc
	cat >packages/new-svc/package.json <<-'JSON'
		{
		  "name": "new-svc",
		  "version": "1.0.0",
		  "dependencies": {
		    "is-odd": "3.0.1"
		  }
		}
	JSON

	run aube install
	assert_success
	assert_link_exists packages/new-svc/node_modules/is-odd
	assert_file_exists packages/new-svc/aube-lock.yaml
}

@test "sharedWorkspaceLockfile=false: removing a member busts the warm path" {
	_setup_no_shared_workspace
	# A standalone member nothing else depends on, so removing it is clean.
	mkdir -p packages/extra
	cat >packages/extra/package.json <<-'JSON'
		{
		  "name": "extra",
		  "version": "1.0.0",
		  "dependencies": {
		    "is-odd": "3.0.1"
		  }
		}
	JSON

	run aube install
	assert_success
	# The removed member is recorded in the root install state.
	run grep -q "packages/extra" node_modules/.aube-state/state.json
	assert_success

	rm -rf packages/extra

	run aube install
	assert_success
	# The warm path noticed the member vanished and rewrote state
	# without it (a fast-path no-op would have left the stale entry).
	run grep -q "packages/extra" node_modules/.aube-state/state.json
	assert_failure
}

@test "sharedWorkspaceLockfile=true control: repeat install still short-circuits" {
	# Sanity: the default shared layout is unaffected by the per-member
	# warm-path handling — it still anchors on the shared root lockfile.
	cat >package.json <<-'JSON'
		{
		  "name": "ws-root",
		  "version": "0.0.0",
		  "private": true
		}
	JSON
	cat >pnpm-workspace.yaml <<-'YAML'
		packages:
		  - packages/*
		trustPolicy: off
	YAML
	mkdir -p packages/a
	cat >packages/a/package.json <<-'JSON'
		{
		  "name": "@ws/a",
		  "version": "1.0.0",
		  "dependencies": {
		    "is-odd": "3.0.1"
		  }
		}
	JSON

	run aube install
	assert_success
	assert_file_exists aube-lock.yaml
	run test -e packages/a/aube-lock.yaml
	assert_failure

	run aube install
	assert_success
	assert_output --partial "Already up to date"
	refute_output --partial "up to date ("
}

# A config-only root (no package.json) has no lockfile of its own, so the
# member lockfiles are all there is to read (aubepkg/aube issue 2057).
_setup_config_only_root() {
	cat >pnpm-workspace.yaml <<-'YAML'
		sharedWorkspaceLockfile: false
		packages:
		  - web
		  - packages/*
	YAML
	mkdir -p packages/lib web
	cat >packages/lib/package.json <<-'JSON'
		{ "name": "lib", "version": "0.1.0", "dependencies": { "is-number": "6.0.0" } }
	JSON
	cat >web/package.json <<-'JSON'
		{ "name": "web", "version": "1.0.0", "dependencies": { "is-odd": "0.1.2", "lib": "workspace:*" } }
	JSON
}

@test "sharedWorkspaceLockfile=false: frozen install reads member lockfiles without a root lockfile" {
	_setup_config_only_root
	run aube install
	assert_success
	assert_file_not_exists aube-lock.yaml

	run aube install --frozen-lockfile
	assert_success
	rm -rf node_modules web/node_modules packages/lib/node_modules
	cd web
	run aube ci
	assert_success
	assert_file_exists node_modules/is-odd/package.json
	assert_file_exists node_modules/lib/package.json
	assert_file_exists ../packages/lib/node_modules/is-number/package.json
}

@test "sharedWorkspaceLockfile=false: install keeps member-locked versions without a root lockfile" {
	_setup_config_only_root
	run aube install
	assert_success

	sed -i.bak 's/"is-odd": "0.1.2"/"is-odd": ">=0.1.2"/' web/package.json
	run aube install --frozen-lockfile
	assert_failure
	assert_output --partial "lockfile is out of date"

	run aube install
	assert_success
	run grep -A2 "is-odd:" web/aube-lock.yaml
	assert_output --partial "version: 0.1.2"
}

# `web` reaches packages outside its own directory, one of them through
# another `file:` package.
_setup_member_local_deps() {
	cat >pnpm-workspace.yaml <<-'YAML'
		sharedWorkspaceLockfile: false
		packages:
		  - web
	YAML
	mkdir -p web vendor/dep vendor/child vendor/linked
	cat >web/package.json <<-'JSON'
		{ "name": "web", "version": "1.0.0", "dependencies": { "dep": "file:../vendor/dep", "linked": "link:../vendor/linked" } }
	JSON
	echo '{ "name": "dep", "version": "1.0.0", "dependencies": { "child": "file:../child" } }' >vendor/dep/package.json
	echo '{ "name": "child", "version": "1.0.0" }' >vendor/child/package.json
	echo '{ "name": "linked", "version": "1.0.0" }' >vendor/linked/package.json
}

# The member lockfile pnpm writes for it: paths relative to `web`.
_write_member_lockfile() {
	cat >web/pnpm-lock.yaml <<-'YAML'
		lockfileVersion: '9.0'

		settings:
		  autoInstallPeers: true
		  excludeLinksFromLockfile: false

		importers:

		  .:
		    dependencies:
		      dep:
		        specifier: file:../vendor/dep
		        version: file:../vendor/dep
		      linked:
		        specifier: link:../vendor/linked
		        version: link:../vendor/linked

		packages:

		  child@file:../vendor/child:
		    resolution: {directory: ../vendor/child, type: directory}

		  dep@file:../vendor/dep:
		    resolution: {directory: ../vendor/dep, type: directory}

		snapshots:

		  child@file:../vendor/child: {}

		  dep@file:../vendor/dep:
		    dependencies:
		      child: file:../vendor/child
	YAML
}

_assert_member_local_deps_installed() {
	assert_file_exists web/node_modules/dep/package.json
	assert_file_exists web/node_modules/linked/package.json
	# `child` is only reachable through `dep`.
	run node -e 'const dep = require.resolve("dep/package.json", { paths: ["web"] }); require.resolve("child/package.json", { paths: [dep] })'
	assert_success
}

@test "sharedWorkspaceLockfile=false: frozen install reads pnpm's member-relative local paths" {
	_setup_member_local_deps
	_write_member_lockfile

	run aube install --frozen-lockfile
	assert_success
	_assert_member_local_deps_installed
}

@test "sharedWorkspaceLockfile=false: member lockfiles record local paths relative to the member" {
	_setup_member_local_deps

	run aube install
	assert_success
	run cat web/aube-lock.yaml
	assert_output --partial "version: file:../vendor/dep"
	assert_output --partial "version: link:../vendor/linked"
	assert_output --partial "directory: ../vendor/child"

	rm -rf node_modules web/node_modules
	run aube install --frozen-lockfile
	assert_success
	_assert_member_local_deps_installed
}

# Older aube wrote these paths relative to the workspace root.
@test "sharedWorkspaceLockfile=false: frozen install still reads root-relative local paths" {
	_setup_member_local_deps
	_write_member_lockfile
	# Specifiers come from package.json and were member-relative then too.
	sed -i.bak '/specifier:/!s|\.\./vendor/|vendor/|g' web/pnpm-lock.yaml

	run aube install --frozen-lockfile
	assert_success
	_assert_member_local_deps_installed
}

@test "sharedWorkspaceLockfile=false: frozen install accepts member package-lock.json files" {
	_setup_config_only_root
	rm -rf packages/lib
	cat >web/package.json <<-'JSON'
		{ "name": "web", "version": "1.0.0", "dependencies": { "is-odd": "0.1.2" } }
	JSON
	echo '{ "name": "web", "version": "1.0.0", "lockfileVersion": 3, "packages": {} }' >web/package-lock.json
	run aube install --no-frozen-lockfile
	assert_success
	assert_file_not_exists web/aube-lock.yaml

	# Without node_modules the install can't take the warm path.
	rm -rf node_modules web/node_modules
	run aube install --frozen-lockfile
	assert_success
	assert_file_exists web/node_modules/is-odd/package.json
}

@test "sharedWorkspaceLockfile=false: root and member can share a nested file: dependency" {
	_setup_member_local_deps
	echo '{ "name": "root", "version": "1.0.0", "dependencies": { "dep": "file:./vendor/dep" } }' >package.json

	run aube install
	assert_success
	rm -rf node_modules web/node_modules
	run aube install --frozen-lockfile
	assert_success
	_assert_member_local_deps_installed
	run node -e 'const dep = require.resolve("dep/package.json", { paths: ["."] }); require.resolve("child/package.json", { paths: [dep] })'
	assert_success
}

@test "sharedWorkspaceLockfile=false: npm member lockfiles keep member-relative file: paths" {
	_setup_member_local_deps
	# `link:` dependencies aren't recorded in package-lock.json yet.
	echo '{ "name": "web", "version": "1.0.0", "dependencies": { "dep": "file:../vendor/dep" } }' >web/package.json
	echo '{ "name": "web", "version": "1.0.0", "lockfileVersion": 3, "packages": {} }' >web/package-lock.json

	run aube install --no-frozen-lockfile
	assert_success
	run cat web/package-lock.json
	assert_output --partial '"resolved": "../vendor/dep"'

	rm -rf node_modules web/node_modules
	run aube install --frozen-lockfile
	assert_success
	assert_file_exists web/node_modules/dep/package.json
}

# pnpm records a sibling dependency as `link:` relative to the member and
# rejects a version it has no package entry for.
@test "sharedWorkspaceLockfile=false: member lockfile records a sibling as link:, and the old version form still reads" {
	_setup_config_only_root
	run aube install
	assert_success
	run grep -A2 " lib:" web/aube-lock.yaml
	assert_output --partial "specifier: workspace:*"
	assert_output --partial "version: link:../packages/lib"

	rm -rf node_modules web/node_modules packages/lib/node_modules
	run aube install --frozen-lockfile
	assert_success
	assert_link_exists web/node_modules/lib
	assert_file_exists web/node_modules/lib/package.json

	# Older aube wrote the sibling's version instead.
	sed -i.bak 's|version: link:../packages/lib|version: 0.1.0|' web/aube-lock.yaml
	run grep -A2 " lib:" web/aube-lock.yaml
	assert_output --partial "version: 0.1.0"
	rm -rf node_modules web/node_modules packages/lib/node_modules
	run aube install --frozen-lockfile
	assert_success
	assert_file_exists web/node_modules/lib/package.json

	# The next resolve rewrites it.
	run aube add is-number@6.0.0 --filter web
	assert_success
	run grep -A2 " lib:" web/aube-lock.yaml
	assert_output --partial "version: link:../packages/lib"
}

@test "excludeLinksFromLockfile keeps workspace: and ranged siblings, so a frozen install passes" {
	_setup_config_only_root
	echo 'excludeLinksFromLockfile: true' >>pnpm-workspace.yaml
	echo 'linkWorkspacePackages: true' >>pnpm-workspace.yaml
	for case in "false workspace:*" "true workspace:*" "false ^0.1.0"; do
		read -r shared range <<<"$case"
		sed -i.bak "s/\"lib\": \"[^\"]*\"/\"lib\": \"$range\"/" web/package.json
		sed -i.bak "s/sharedWorkspaceLockfile: .*/sharedWorkspaceLockfile: $shared/" pnpm-workspace.yaml
		rm -rf aube-lock.yaml web/aube-lock.yaml packages/lib/aube-lock.yaml
		rm -rf node_modules web/node_modules packages/lib/node_modules
		run aube install
		assert_success
		rm -rf node_modules web/node_modules packages/lib/node_modules
		run aube install --frozen-lockfile
		assert_success
		assert_file_exists web/node_modules/lib/package.json
	done
}
