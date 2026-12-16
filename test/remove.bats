#!/usr/bin/env bats

setup() {
	load 'test_helper/common_setup'
	_common_setup
}

teardown() {
	_common_teardown
}

@test "aube remove: removes a package" {
	cat >package.json <<'EOF'
{
  "name": "test-remove",
  "version": "0.0.0",
  "dependencies": {
    "is-odd": "^3.0.1",
    "is-even": "^1.0.0"
  }
}
EOF

	run aube install
	assert_success
	assert_file_exists node_modules/is-odd/index.js
	assert_file_exists node_modules/is-even/index.js

	run aube remove is-odd
	assert_success

	# package.json should no longer have is-odd
	run cat package.json
	refute_output --partial '"is-odd"'
	assert_output --partial '"is-even"'

	# node_modules should still have is-even but not is-odd as a top-level dep
	assert_file_exists node_modules/is-even/index.js
}

@test "aube remove: prunes a single-project lockfile without resolution" {
	cat >package.json <<'EOF'
{
  "name": "test-remove-offline",
  "version": "0.0.0",
  "dependencies": {
    "is-odd": "3.0.1",
    "is-even": "1.0.0"
  }
}
EOF

	run aube install
	assert_success
	run aube remove --registry http://127.0.0.1:9 --fetch-retries 0 --fetch-timeout 50 is-odd
	assert_success
	assert_output --partial "Pruned lockfile"
	refute_output --partial "Resolved"
	run test -e node_modules/is-odd
	assert_failure
	assert_file_exists node_modules/is-even/index.js
}

@test "aube remove: drops a package only retained as an optional peer" {
	for format in aube npm; do
		mkdir "$format"
		cp .npmrc "$format/.npmrc"
		pushd "$format" >/dev/null
		lockfile=aube-lock.yaml
		if [ "$format" = npm ]; then
			lockfile=package-lock.json
			printf '{"lockfileVersion":3,"packages":{}}\n' >"$lockfile"
		fi
		cat >package.json <<'EOF'
{
  "name": "test-remove-optional-peer",
  "version": "0.0.0",
  "dependencies": {
    "fdir": "6.5.0",
    "picomatch": "4.0.4"
  }
}
EOF
		run aube install --ignore-scripts
		assert_success
		assert_file_exists "$lockfile"
		run grep -E 'picomatch@4[.]0[.]4|node_modules/picomatch' "$lockfile"
		assert_success
		run env NODE_PATH="$PWD/node_modules/.aube/node_modules" node -e 'require("picomatch")'
		assert_success

		run aube remove picomatch --ignore-scripts
		assert_success
		run node -e 'require("node:assert/strict").equal(require("./package.json").dependencies.picomatch, undefined)'
		assert_success
		run env NODE_PATH="$PWD/node_modules/.aube/node_modules" node -e '
const assert = require("node:assert/strict");
assert.throws(() => require.resolve("picomatch"), { code: "MODULE_NOT_FOUND" });
require("fdir");
'
		assert_success
		# Cached virtual-store entries may remain; the active hidden hoist
		# must no longer expose the removed package to bin shims.
		run test -L node_modules/.aube/node_modules/picomatch
		assert_failure
		assert_file_exists "$lockfile"
		run grep -E 'picomatch@4[.]0[.]4|node_modules/picomatch' "$lockfile"
		assert_failure 1
		run aube install --frozen-lockfile --ignore-scripts
		assert_success
		popd >/dev/null
	done
}

@test "aube remove: pruned relink fetches a missing retained artifact" {
	cat >package.json <<'EOF'
{
  "name": "test-remove-refetch",
  "version": "0.0.0",
  "dependencies": {
    "is-odd": "3.0.1",
    "is-even": "1.0.0"
  }
}
EOF

	run aube install
	assert_success
	store_v1="$(aube store path)"
	[ -d "$store_v1/files" ]
	rm -rf "$store_v1/files" node_modules
	run aube remove is-odd
	assert_success
	assert_output --partial "Pruned lockfile"
	assert_file_exists node_modules/is-even/index.js
}

@test "aube remove: stale retained dependency falls back to resolution" {
	cat >package.json <<'EOF'
{
  "name": "test-remove-stale-retained",
  "version": "0.0.0",
  "dependencies": {
    "is-odd": "3.0.1",
    "is-even": "1.0.0"
  }
}
EOF

	run aube install
	assert_success
	cat >package.json <<'EOF'
{
  "name": "test-remove-stale-retained",
  "version": "0.0.0",
  "dependencies": {
    "is-odd": "3.0.1",
    "is-even": "^1.0.0"
  }
}
EOF

	run aube remove is-odd
	assert_success
	assert_output --partial "Resolved"
	refute_output --partial "Pruned lockfile"
}

@test "aube remove: retained local dependency keeps the prune relink offline" {
	mkdir local-pkg
	cat >local-pkg/package.json <<'EOF'
{"name":"local-pkg","version":"1.0.0","main":"index.js"}
EOF
	echo 'module.exports = 42' >local-pkg/index.js
	cat >package.json <<'EOF'
{
  "name": "test-remove-local-retained",
  "version": "0.0.0",
  "dependencies": {
    "is-odd": "3.0.1",
    "local-pkg": "file:./local-pkg"
  }
}
EOF

	run aube install
	assert_success
	rm -rf node_modules
	run aube remove --registry http://127.0.0.1:9 --fetch-retries 0 --fetch-timeout 50 is-odd
	assert_success
	assert_output --partial "Pruned lockfile"
	assert_file_exists node_modules/local-pkg/index.js
}

@test "aube remove: removed override falls back to resolution" {
	cat >package.json <<'EOF'
{
  "name": "test-remove-override",
  "version": "0.0.0",
  "dependencies": {
    "is-odd": "3.0.1",
    "is-even": "1.0.0"
  },
  "pnpm": {
    "overrides": { "is-odd": "3.0.1" }
  }
}
EOF

	run aube install
	assert_success
	run aube remove is-odd
	assert_success
	assert_output --partial "Resolved"
	refute_output --partial "Pruned lockfile"
}

@test "aube remove: preserves package.json top-level key order" {
	cat >package.json <<'EOF'
{
  "name": "test-remove-order",
  "version": "0.0.0",
  "license": "MIT",
  "scripts": {
    "test": "echo test"
  },
  "dependencies": {
    "is-even": "^1.0.0",
    "is-odd": "^3.0.1"
  }
}
EOF

	run aube install
	assert_success

	run aube remove is-odd
	assert_success

	run node -e 'console.log(Object.keys(require("./package.json")).join(","))'
	assert_success
	assert_output 'name,version,license,scripts,dependencies'
}

@test "aube remove: errors on unknown package" {
	cat >package.json <<'EOF'
{
  "name": "test-remove-unknown",
  "version": "0.0.0",
  "dependencies": {
    "is-odd": "^3.0.1"
  }
}
EOF

	run aube remove nonexistent
	assert_failure
	assert_output --partial "not a dependency"
}

@test "aube remove: invalid packageExtensions leave package.json unchanged" {
	cat >package.json <<'EOF'
{
  "name": "test-remove-invalid-extensions",
  "version": "0.0.0",
  "dependencies": {
    "is-odd": "^3.0.1"
  },
  "packageExtensions": []
}
EOF
	before="$(cat package.json)"

	run aube remove is-odd
	assert_failure
	assert_output --partial "ERR_AUBE_INVALID_PACKAGE_EXTENSION"
	refute_output --partial "  - is-odd"
	after="$(cat package.json)"
	[ "$before" = "$after" ]
}

@test "aube remove: removes dev dependency" {
	cat >package.json <<'EOF'
{
  "name": "test-remove-dev",
  "version": "0.0.0",
  "dependencies": {},
  "devDependencies": {
    "is-odd": "^3.0.1"
  }
}
EOF

	run aube install
	assert_success

	run aube remove is-odd
	assert_success

	run cat package.json
	refute_output --partial '"is-odd"'
}

@test "aube remove --save-dev only removes from devDependencies" {
	cat >package.json <<'EOF'
{
  "name": "test-remove-save-dev",
  "version": "0.0.0",
  "dependencies": {
    "is-odd": "^3.0.1"
  },
  "devDependencies": {
    "is-odd": "^3.0.1"
  }
}
EOF

	run aube remove --save-dev is-odd
	assert_success

	run node -e 'const p=require("./package.json"); if (!p.dependencies["is-odd"]) process.exit(1); if (p.devDependencies && p.devDependencies["is-odd"]) process.exit(2)'
	assert_success
}

@test "aube remove --save-dev retains an overlapping optional dependency" {
	cat >package.json <<'EOF'
{
  "name": "test-remove-overlap",
  "version": "0.0.0",
  "devDependencies": {
    "is-number": "7.0.0"
  },
  "optionalDependencies": {
    "is-number": "7.0.0"
  }
}
EOF

	run aube install
	assert_success
	run aube remove --save-dev is-number
	assert_success
	assert_output --partial "Pruned lockfile"
	assert_file_exists node_modules/is-number/index.js
	run grep -F 'optionalDependencies:' aube-lock.yaml
	assert_success
}

@test "aube remove --save-dev resolves an incompatible overlapping dependency" {
	cat >package.json <<'EOF'
{
  "name": "test-remove-incompatible-overlap",
  "version": "0.0.0",
  "devDependencies": {
    "is-number": "6.0.0"
  },
  "optionalDependencies": {
    "is-number": "7.0.0"
  }
}
EOF

	run aube install
	assert_success
	run aube remove --save-dev is-number
	assert_success
	assert_output --partial "Resolved"
	run jq -e '.version == "7.0.0"' node_modules/is-number/package.json
	assert_success
}

@test "aube remove: removes multiple packages" {
	cat >package.json <<'EOF'
{
  "name": "test-remove-multi",
  "version": "0.0.0",
  "dependencies": {
    "is-odd": "^3.0.1",
    "is-even": "^1.0.0"
  }
}
EOF

	run aube install
	assert_success

	run aube remove is-odd is-even
	assert_success

	run cat package.json
	refute_output --partial '"is-odd"'
	refute_output --partial '"is-even"'
}

@test "aube remove: workspace member keeps workspace dependency and writes no member lockfile" {
	mkdir -p packages/app packages/local
	printf '%s\n' '{"name":"root","private":true}' >package.json
	printf 'packages:\n  - packages/*\n' >pnpm-workspace.yaml
	printf '%s\n' '{"name":"local","version":"1.0.0"}' >packages/local/package.json
	printf '%s\n' '{"name":"app","dependencies":{"local":"workspace:*","is-odd":"3.0.1"}}' >packages/app/package.json
	run aube install --ignore-scripts
	assert_success
	cd packages/app
	run aube remove is-odd --ignore-scripts
	assert_success
	assert_file_not_exists aube-lock.yaml
	run grep -F 'is-odd' ../../aube-lock.yaml
	assert_failure 1
	run grep -F 'workspace:*' package.json
	assert_success
	run node -e 'require.resolve("local/package.json")'
	assert_success
}

@test "aube remove: workspace member without workspace deps writes no member lockfile" {
	mkdir -p packages/app
	printf '%s\n' '{"name":"root","private":true}' >package.json
	printf 'packages:\n  - packages/*\n' >pnpm-workspace.yaml
	printf '%s\n' '{"name":"app","dependencies":{"is-odd":"3.0.1","is-number":"6.0.0"}}' >packages/app/package.json
	run aube install --ignore-scripts
	assert_success
	cd packages/app
	run aube remove is-odd --ignore-scripts
	assert_success
	assert_file_not_exists aube-lock.yaml
	run grep -F 'is-odd' ../../aube-lock.yaml
	assert_failure 1
}

@test "aube remove: workspace root removal keeps members' locked versions" {
	mkdir -p packages/app
	printf '%s\n' '{"name":"root","private":true,"dependencies":{"is-odd":"3.0.1"}}' >package.json
	printf 'packages:\n  - packages/*\n' >pnpm-workspace.yaml
	printf '%s\n' '{"name":"app","dependencies":{"is-number":"6.0.0"}}' >packages/app/package.json
	run aube install --ignore-scripts
	assert_success
	# Widen the member's range so a re-resolve would move it off 6.0.0.
	printf '%s\n' '{"name":"app","dependencies":{"is-number":">=6.0.0"}}' >packages/app/package.json
	sed "s/specifier: 6.0.0/specifier: '>=6.0.0'/" aube-lock.yaml >aube-lock.yaml.tmp
	mv aube-lock.yaml.tmp aube-lock.yaml
	run aube remove is-odd --ignore-scripts
	assert_success
	run grep -F 'is-odd' aube-lock.yaml
	assert_failure 1
	run grep -F 'is-number@6.0.0' aube-lock.yaml
	assert_success
	run grep -F 'is-number@7.0.0' aube-lock.yaml
	assert_failure 1
}

@test "aube remove: prunes a shared workspace lockfile without resolution" {
	mkdir -p packages/app
	printf '%s\n' '{"name":"root","private":true,"dependencies":{"is-odd":"3.0.1","is-even":"1.0.0"}}' >package.json
	printf 'packages:\n  - packages/*\n' >pnpm-workspace.yaml
	printf '%s\n' '{"name":"app","dependencies":{"is-number":"6.0.0","is-odd":"3.0.1"}}' >packages/app/package.json
	run aube install --ignore-scripts
	assert_success

	# An unreachable registry proves neither removal resolves.
	run aube remove --registry http://127.0.0.1:9 --fetch-retries 0 --fetch-timeout 50 is-even --ignore-scripts
	assert_success
	assert_output --partial "Pruned lockfile"
	refute_output --partial "Resolved"
	run grep -F 'is-even@1.0.0' aube-lock.yaml
	assert_failure 1
	run test -e node_modules/is-even
	assert_failure
	# The member still depends on is-odd, so the root's removal of it keeps
	# the package for the member.
	run aube remove --registry http://127.0.0.1:9 --fetch-retries 0 --fetch-timeout 50 is-odd --ignore-scripts
	assert_success
	assert_output --partial "Pruned lockfile"
	run test -e node_modules/is-odd
	assert_failure
	assert_file_exists packages/app/node_modules/is-odd/package.json

	cd packages/app
	run aube remove --registry http://127.0.0.1:9 --fetch-retries 0 --fetch-timeout 50 is-number --ignore-scripts
	assert_success
	assert_output --partial "Pruned lockfile"
	assert_file_not_exists aube-lock.yaml
	run test -e node_modules/is-number
	assert_failure
	assert_file_exists node_modules/is-odd/package.json
	cd ../..
	run aube install --frozen-lockfile --ignore-scripts
	assert_success
}

@test "aube remove: prunes a member dependency in a workspace without a root package.json" {
	mkdir -p packages/app
	printf 'packages:\n  - packages/*\n' >pnpm-workspace.yaml
	printf '%s\n' '{"name":"app","dependencies":{"is-number":"6.0.0","is-odd":"3.0.1"}}' >packages/app/package.json
	run aube install --ignore-scripts
	assert_success
	assert_file_not_exists package.json

	cd packages/app
	run aube remove --registry http://127.0.0.1:9 --fetch-retries 0 --fetch-timeout 50 is-odd --ignore-scripts
	assert_success
	assert_output --partial "Pruned lockfile"
	run test -e node_modules/is-odd
	assert_failure
	cd ../..
	assert_file_not_exists package.json
	run grep -F 'is-odd@3.0.1' aube-lock.yaml
	assert_failure 1
}

@test "aube remove: resolves a shared workspace lockfile when packageExtensions or a pnpmfile is configured" {
	mkdir -p packages/app
	printf '%s\n' '{"name":"root","private":true,"dependencies":{"is-odd":"3.0.1","is-even":"1.0.0"}}' >package.json
	printf 'packages:\n  - packages/*\n' >pnpm-workspace.yaml
	printf '%s\n' '{"name":"app","dependencies":{"is-number":"6.0.0"}}' >packages/app/package.json
	run aube install --ignore-scripts
	assert_success

	# aube-lock.yaml records no checksum for either, so pruning could not
	# tell whether the locked graph still reflects them.
	printf 'packageExtensions:\n  is-odd:\n    peerDependenciesMeta:\n      is-even:\n        optional: true\n' >>pnpm-workspace.yaml
	run aube remove is-even --ignore-scripts
	assert_success
	refute_output --partial "Pruned lockfile"

	printf 'packages:\n  - packages/*\n' >pnpm-workspace.yaml
	echo 'module.exports = { hooks: { readPackage: (pkg) => pkg } }' >.pnpmfile.cjs
	cd packages/app
	run aube remove is-number --ignore-scripts
	assert_success
	refute_output --partial "Pruned lockfile"
}

@test "aube remove: leaves a shared workspace lockfile alone under --frozen-lockfile" {
	mkdir -p packages/app
	printf '%s\n' '{"name":"root","private":true,"dependencies":{"is-odd":"3.0.1"}}' >package.json
	printf 'packages:\n  - packages/*\n' >pnpm-workspace.yaml
	printf '%s\n' '{"name":"app","dependencies":{"is-number":"6.0.0"}}' >packages/app/package.json
	run aube install --ignore-scripts
	assert_success
	cp aube-lock.yaml lock.before

	# The frozen install must see the lockfile as it was, so it rejects the
	# manifest edit instead of accepting a lockfile remove rewrote first.
	cd packages/app
	run aube remove --frozen-lockfile is-number --ignore-scripts
	assert_failure
	refute_output --partial "Pruned lockfile"
	cd ../..
	run cmp aube-lock.yaml lock.before
	assert_success
}

@test "aube remove: does not write a shared workspace lockfile when lockfile=false" {
	mkdir -p packages/app
	printf '%s\n' '{"name":"root","private":true,"dependencies":{"is-odd":"3.0.1"}}' >package.json
	printf 'packages:\n  - packages/*\n' >pnpm-workspace.yaml
	printf '%s\n' '{"name":"app","dependencies":{"is-number":"6.0.0"}}' >packages/app/package.json
	run aube install --ignore-scripts
	assert_success
	cp aube-lock.yaml lock.before
	echo "lockfile=false" >>.npmrc

	cd packages/app
	run aube remove is-number --ignore-scripts
	assert_success
	refute_output --partial "Pruned lockfile"
	cd ../..
	run cmp aube-lock.yaml lock.before
	assert_success
}
