#!/usr/bin/env bats

setup() {
	load 'test_helper/common_setup'
	_common_setup
}

teardown() {
	_common_teardown
}

# Set up a fixture with both prod and dev deps so every filter path has
# something to show. is-odd has is-number as a transitive — handy for
# --depth tests.
_setup_mixed_fixture() {
	cat >package.json <<'JSON'
{
  "name": "list-test",
  "version": "1.2.3",
  "dependencies": {
    "is-odd": "^3.0.1"
  },
  "devDependencies": {
    "is-number": "^7.0.0"
  }
}
JSON
	run aube install
	assert_success
}

@test "aube list prints project header and grouped deps" {
	_setup_mixed_fixture
	run aube list
	assert_success
	assert_output --partial "list-test@1.2.3"
	assert_output --partial "dependencies:"
	assert_output --partial "is-odd 3.0.1"
	assert_output --partial "devDependencies:"
	assert_output --partial "is-number 7.0.0"
}

@test "aube ls is an alias for aube list" {
	_setup_mixed_fixture
	run aube ls
	assert_success
	assert_output --partial "is-odd 3.0.1"
}

@test "aube ll prints the list tree with --long metadata" {
	_setup_mixed_fixture
	run aube ll
	assert_success
	assert_output --partial "is-odd 3.0.1"
	# --long mode appends the virtual-store path; the plain `aube list`
	# output above never contains `.aube/`, so seeing it here proves the
	# hidden alias set long=true instead of falling through to default.
	assert_output --partial ".aube/"
}

@test "aube la matches aube ll byte-for-byte" {
	_setup_mixed_fixture
	run aube ll
	assert_success
	local ll_out="$output"
	run aube la
	assert_success
	[ "$output" = "$ll_out" ]
}

@test "aube recursive ll wrapper lists workspace importers" {
	cat >package.json <<'JSON'
{ "name": "root", "version": "0.0.0", "private": true }
JSON
	cat >pnpm-workspace.yaml <<'YAML'
packages:
  - packages/*
YAML
	mkdir -p packages/a packages/b
	cat >packages/a/package.json <<'JSON'
{ "name": "a", "version": "1.0.0", "dependencies": { "is-odd": "3.0.1" } }
JSON
	cat >packages/b/package.json <<'JSON'
{ "name": "b", "version": "1.0.0", "dependencies": { "is-number": "7.0.0" } }
JSON

	run aube install
	assert_success

	run aube recursive ll
	assert_success
	assert_output --partial "a@1.0.0"
	assert_output --partial "b@1.0.0"
	assert_output --partial "is-odd 3.0.1"
	assert_output --partial "is-number 7.0.0"
}

@test "aube list --prod shows only production deps" {
	_setup_mixed_fixture
	run aube list --prod
	assert_success
	assert_output --partial "is-odd 3.0.1"
	refute_output --partial "devDependencies:"
	refute_output --partial "is-number 7.0.0"
}

@test "aube list -P is a short alias for --prod" {
	_setup_mixed_fixture
	run aube list -P
	assert_success
	assert_output --partial "is-odd"
	refute_output --partial "is-number 7.0.0"
}

@test "aube list --dev shows only devDependencies" {
	_setup_mixed_fixture
	run aube list --dev
	assert_success
	assert_output --partial "is-number 7.0.0"
	refute_output --partial "dependencies:
└── is-odd"
}

@test "aube list --depth=0 omits transitive deps" {
	_setup_mixed_fixture
	run aube list --depth=0
	assert_success
	# is-odd depends on is-number@6.0.0 (transitive). depth=0 should hide it.
	refute_output --partial "└── is-number 6.0.0"
}

@test "aube list --depth=2 includes transitives" {
	_setup_mixed_fixture
	run aube list --depth=2
	assert_success
	assert_output --partial "is-odd 3.0.1"
	# is-odd → is-number@6.0.0 (the transitive version, not the dev one at 7.0.0)
	assert_output --partial "is-number 6.0.0"
}

@test "aube list --depth=Infinity accepts 'Infinity' as alias for max" {
	_setup_mixed_fixture
	run aube list --depth=Infinity
	assert_success
	# Same content as --depth=2 for this small fixture
	assert_output --partial "is-odd 3.0.1"
}

@test "aube list --json emits a valid JSON array" {
	_setup_mixed_fixture
	run aube list --json
	assert_success
	# Round-trip through node to prove it parses and has the expected shape.
	# Use BATS_TEST_TMPDIR (per-test, isolated) rather than a shared /tmp
	# path so parallel runs (CI matrix, --jobs N) don't clobber each other.
	local json_path="$BATS_TEST_TMPDIR/aube-list-output.json"
	echo "$output" >"$json_path"
	JSON_PATH="$json_path" run node -e '
		const data = JSON.parse(require("fs").readFileSync(process.env.JSON_PATH, "utf8"));
		if (!Array.isArray(data)) throw new Error("not an array");
		const root = data[0];
		if (root.name !== "list-test") throw new Error("wrong name: " + root.name);
		if (!root.dependencies || !root.dependencies["is-odd"]) throw new Error("missing is-odd");
		if (!root.devDependencies || !root.devDependencies["is-number"]) throw new Error("missing is-number");
		console.log("ok");
	'
	assert_success
	assert_output --partial "ok"
}

@test "aube list --lockfile-only reads the lockfile without node_modules" {
	cat >package.json <<'JSON'
{
  "name": "list-lockfile-only",
  "version": "1.0.0",
  "devDependencies": {
    "is-odd": "3.0.1"
  }
}
JSON

	run aube install --lockfile-only
	assert_success
	[ ! -e node_modules ]

	run aube list --json --lockfile-only is-odd
	assert_success
	[ ! -e node_modules ]
	assert_output --partial '"is-odd"'
	assert_output --partial '"version": "3.0.1"'
}

@test "aube list --parseable emits tab-separated lines" {
	_setup_mixed_fixture
	run aube list --parseable
	assert_success
	# Each line should be <dep_path>\t<name>\t<version>
	run bash -c 'aube list --parseable | awk -F"\t" "NF != 3 { exit 1 }"'
	assert_success
	# Output includes the prod dep
	aube list --parseable | grep -q 'is-odd@3.0.1'
}

@test "aube list <pattern> filters by name prefix" {
	_setup_mixed_fixture
	run aube list is-odd
	assert_success
	assert_output --partial "is-odd 3.0.1"
	refute_output --partial "is-number 7.0.0"
}

@test "aube list lists the workspace member it runs in" {
	cat >pnpm-workspace.yaml <<'YAML'
packages:
  - packages/*
YAML
	cat >package.json <<'JSON'
{ "name": "root", "version": "0.0.0", "private": true, "dependencies": { "is-odd": "3.0.1" } }
JSON
	mkdir -p packages/lib-a
	cat >packages/lib-a/package.json <<'JSON'
{ "name": "@scope/lib-a", "version": "1.0.0", "dependencies": { "is-number": "7.0.0" } }
JSON

	run aube install
	assert_success

	mkdir packages/lib-a/src
	cd packages/lib-a/src
	run aube list
	assert_success
	assert_output --partial "@scope/lib-a@1.0.0"
	assert_output --partial "is-number 7.0.0"
	refute_output --partial "is-odd"

	run aube list --json
	assert_success
	assert_output --partial '"name": "@scope/lib-a"'
	refute_output --partial '"is-odd"'

	run aube list --parseable
	assert_success
	assert_output --partial "is-number@7.0.0"
	refute_output --partial "is-odd"
}

@test "aube install shows a workspace dep's version without a lockfile" {
	cat >pnpm-workspace.yaml <<'YAML'
packages:
  - packages/*
YAML
	cat >package.json <<'JSON'
{ "name": "root", "private": true, "dependencies": { "lib": "workspace:*" } }
JSON
	mkdir -p packages/lib
	cat >packages/lib/package.json <<'JSON'
{ "name": "lib", "version": "1.4.0" }
JSON

	run aube install
	assert_success
	assert_output --partial "+ lib@1.4.0"
	refute_output --partial "lib@?"

	run aube list
	assert_success
	assert_output --partial "lib 1.4.0"
}

@test "aube list without a lockfile prints a friendly message" {
	echo '{"name":"empty","version":"1.0.0"}' >package.json
	run aube list
	assert_success
	assert_output --partial "No lockfile found"
}

@test "aube list with no dependencies prints (no dependencies)" {
	cat >package.json <<'JSON'
{ "name": "empty", "version": "1.0.0" }
JSON
	# Populate an empty lockfile by running install
	run aube install
	assert_success
	run aube list
	assert_success
	assert_output --partial "(no dependencies)"
}

@test "aube ll --long honors virtualStoreDir override" {
	# Regression: before this fix, `list --long` printed
	# `./node_modules/.aube/<entry>` regardless of the user's
	# configured virtualStoreDir, pointing at a path that didn't
	# exist on disk once the store was relocated.
	_setup_mixed_fixture_with_vstore() {
		cat >package.json <<-'JSON'
			{
			  "name": "list-vstore-test",
			  "version": "1.0.0",
			  "dependencies": { "is-odd": "^3.0.1" }
			}
		JSON
		cat >>.npmrc <<-'EOF'

			virtual-store-dir=node_modules/vstore
		EOF
		run aube install
		assert_success
	}
	_setup_mixed_fixture_with_vstore
	run aube ll
	assert_success
	assert_output --partial "is-odd 3.0.1"
	# Points at the real store path...
	assert_output --partial "(./node_modules/vstore/"
	# ...and not the default.
	refute_output --partial "(./node_modules/.aube/"
}

@test "aube ll --long uses absolute path when virtualStoreDir is outside modulesDir" {
	cat >package.json <<-'JSON'
		{
		  "name": "list-vstore-outside",
		  "version": "1.0.0",
		  "dependencies": { "is-odd": "^3.0.1" }
		}
	JSON
	# Point at a directory genuinely outside the project root so the
	# relative form the helper would otherwise pick contains `..` and
	# falls back to the absolute display. `$PWD/.vstore-abs` would
	# *still* be a child of cwd — its `pathdiff` relativizes to
	# `.vstore-abs`, so the assertion has to match the same relative
	# path the helper emits for it (CI caught this).
	local outside_vstore
	outside_vstore="$(mktemp -d "$(dirname "$TEST_TEMP_DIR")/outside-vstore.XXXXXX")"
	trap 'rm -rf "$outside_vstore"' RETURN
	cat >>.npmrc <<-EOF

		virtual-store-dir=$outside_vstore
	EOF
	run aube install
	assert_success
	run aube ll
	assert_success
	assert_output --partial "($outside_vstore/"
}

@test "aube ll --long points a workspace dep at the member directory" {
	cat >pnpm-workspace.yaml <<'YAML'
packages:
  - packages/*
YAML
	cat >package.json <<'JSON'
{ "name": "root", "private": true, "dependencies": { "lib": "workspace:*" } }
JSON
	mkdir -p packages/lib
	cat >packages/lib/package.json <<'JSON'
{ "name": "lib", "version": "1.4.0" }
JSON
	run aube install
	assert_success

	run aube ll
	assert_success
	assert_output --regexp '└── lib .*  \(\./packages[/\]lib\)'
	refute_output --partial ".aube/lib@"
}

@test "aube ll --long points a link: dep at its target, not a same-named member" {
	cat >pnpm-workspace.yaml <<'YAML'
packages:
  - packages/*
YAML
	cat >package.json <<'JSON'
{ "name": "root", "private": true, "dependencies": { "lib": "link:./external/lib" } }
JSON
	mkdir -p packages/lib external/lib
	echo '{ "name": "lib", "version": "1.4.0" }' >packages/lib/package.json
	echo '{ "name": "lib", "version": "9.0.0" }' >external/lib/package.json
	run aube install
	assert_success

	run aube ll
	assert_success
	assert_output --regexp '└── lib 9\.0\.0  \(\./external[/\]lib\)'
}

@test "aube list --json emits from, version and path for every node" {
	cat >package.json <<'JSON'
{
  "name": "list-paths",
  "version": "1.0.0",
  "dependencies": { "is-odd": "3.0.1", "num": "npm:is-number@7.0.0" }
}
JSON
	run aube install
	assert_success

	aube list --json --depth=Infinity >out.json
	run node -e '
		const fs = require("fs");
		const deps = require("./out.json")[0].dependencies;
		const check = (node, from, version) => {
			if (node.from !== from) throw new Error("from: " + node.from);
			if (node.version !== version) throw new Error("version: " + node.version);
			if (!require("path").isAbsolute(node.path)) throw new Error("relative: " + node.path);
			const pkg = JSON.parse(fs.readFileSync(node.path + "/package.json"));
			if (pkg.name !== from) throw new Error("path: " + node.path);
		};
		check(deps["is-odd"], "is-odd", "3.0.1");
		check(deps["is-odd"].dependencies["is-number"], "is-number", "6.0.0");
		check(deps.num, "is-number", "7.0.0");
	'
	assert_success
}

@test "aube list --json expands a workspace member's own dependencies" {
	cat >pnpm-workspace.yaml <<'YAML'
packages:
  - packages/*
YAML
	echo '{ "name": "root", "private": true }' >package.json
	mkdir -p packages/app packages/lib
	cat >packages/app/package.json <<'JSON'
{ "name": "app", "version": "1.0.0", "dependencies": { "lib": "workspace:*" } }
JSON
	cat >packages/lib/package.json <<'JSON'
{
  "name": "lib",
  "version": "1.0.0",
  "dependencies": { "is-odd": "3.0.1", "app": "workspace:*" },
  "devDependencies": { "is-number": "7.0.0" }
}
JSON
	run aube install
	assert_success

	aube list --prod --json --depth=Infinity --filter=app >out.json
	run node -e '
		const lib = require("./out.json")[0].dependencies.lib;
		if (lib.from !== "lib") throw new Error("from: " + lib.from);
		if (lib.version !== "link:../lib") throw new Error("version: " + lib.version);
		if (!require("path").isAbsolute(lib.path)) throw new Error("relative: " + lib.path);
		if (!/packages[\/\\]lib$/.test(lib.path)) throw new Error("path: " + lib.path);
		if (!lib.dependencies["is-odd"].dependencies["is-number"]) throw new Error("not expanded");
		if (lib.dependencies["is-number"]) throw new Error("--prod leaked a devDependency");
		if (!lib.dependencies.app.cycle) throw new Error("cycle not marked");
	'
	assert_success
}

@test "aube list --json follows a transitive file: dependency" {
	mkdir -p parent child
	echo '{ "name": "child", "version": "2.0.0", "dependencies": { "is-number": "7.0.0" } }' >child/package.json
	cat >parent/package.json <<JSON
{ "name": "parent", "version": "1.0.0", "dependencies": { "child": "file:$PWD/child" } }
JSON
	echo '{ "name": "file-edges", "dependencies": { "parent": "file:./parent" } }' >package.json
	run aube install
	assert_success

	aube list --json --depth=Infinity >out.json
	run node -e '
		const child = require("./out.json")[0].dependencies.parent.dependencies.child;
		if (!require("fs").existsSync(child.path + "/package.json")) throw new Error("path: " + child.path);
		if (!child.dependencies["is-number"]) throw new Error("not expanded");
	'
	assert_success
}

@test "aube list --json predicts hoisted paths before an install" {
	echo 'nodeLinker: hoisted' >pnpm-workspace.yaml
	echo '{ "name": "hoisted-plan", "dependencies": { "is-odd": "3.0.1" } }' >package.json
	run aube install --lockfile-only
	assert_success

	aube list --json --depth=Infinity >planned.json
	run aube install
	assert_success
	run node -e '
		const fs = require("fs");
		const dep = require("./planned.json")[0].dependencies["is-odd"];
		for (const node of [dep, dep.dependencies["is-number"]]) {
			if (node.path.includes(".aube")) throw new Error("isolated path: " + node.path);
			if (!fs.existsSync(node.path + "/package.json")) throw new Error("path: " + node.path);
		}
	'
	assert_success
}

@test "aube list --json expands a member linked by a symlinked absolute path" {
	cat >pnpm-workspace.yaml <<'YAML'
packages:
  - packages/*
YAML
	mkdir -p packages/lib
	echo '{ "name": "lib", "version": "1.0.0", "dependencies": { "is-number": "7.0.0" } }' >packages/lib/package.json
	_skip_on_windows "ln -s does not create a symlink under Git Bash"
	# The link spells the project through a symlink, as macOS temp dirs do.
	ln -s "$PWD" "$PWD.alias"
	echo "{ \"name\": \"root\", \"dependencies\": { \"lib\": \"link:$PWD.alias/packages/lib\" } }" >package.json
	run aube install
	assert_success

	aube list --json --depth=Infinity >out.json
	run node -e '
		const lib = require("./out.json")[0].dependencies.lib;
		if (lib.version !== "link:packages/lib") throw new Error("version: " + lib.version);
		if (!lib.dependencies || !lib.dependencies["is-number"]) throw new Error("not expanded");
	'
	assert_success
}

@test "aube list in a yarn workspace member keeps listing the root" {
	echo '{ "name": "root", "private": true, "workspaces": ["packages/*"], "dependencies": { "is-number": "7.0.0" } }' >package.json
	mkdir -p packages/app
	echo '{ "name": "app", "version": "1.0.0" }' >packages/app/package.json
	cat >yarn.lock <<'LOCK'
# yarn lockfile v1

is-number@7.0.0:
  version "7.0.0"
  resolved "https://registry.yarnpkg.com/is-number/-/is-number-7.0.0.tgz"
LOCK

	cd packages/app
	run aube list
	assert_success
	assert_output --partial "root@"
	assert_output --partial "is-number 7.0.0"
}

@test "aube list --json uses the installed modulesDir with legacy layout state" {
	cat >pnpm-workspace.yaml <<'YAML'
packages:
  - packages/*
YAML
	cat >.npmrc <<'EOF2'
node-linker=hoisted
hoisting-limits=workspaces
modules-dir=vendor/modules
stateDir=.state
EOF2
	echo '{ "name": "root", "private": true, "dependencies": { "is-odd": "3.0.1" } }' >package.json
	for member in app lib; do
		mkdir -p "packages/$member"
		echo "{ \"name\": \"$member\", \"version\": \"1.0.0\", \"dependencies\": { \"is-number\": \"7.0.0\" } }" >"packages/$member/package.json"
	done
	run aube install
	assert_success

	state="$(find . -name state.json -path '*.aube-state*')"
	jq 'del(.layout.modules_dir_name)' "$state" >state.json.tmp
	mv state.json.tmp "$state"
	sed -i.bak '/^modules-dir=/d' .npmrc

	for member in app lib; do
		cd "packages/$member"
		run aube list --json
		assert_success
		assert_output --partial "packages/$member/vendor/modules/is-number"
		cd ../..
	done
}

@test "aube list --json falls back to the current modulesDir for legacy state" {
	cat >pnpm-workspace.yaml <<'YAML'
packages:
  - packages/*
YAML
	printf 'node-linker=hoisted\nmodules-dir=vendor/modules\n' >.npmrc
	echo '{ "name": "root", "private": true }' >package.json
	mkdir -p packages/app
	echo '{ "name": "app", "version": "1.0.0", "dependencies": { "is-number": "7.0.0" } }' >packages/app/package.json
	run aube install
	assert_success

	# No recorded or inferable modulesDir, and no placement sidecar.
	state_dir="$(dirname "$(find . -name state.json -path '*.aube-state*')")"
	jq 'del(.layout.modules_dir_name, .layout.direct_entries["."])' "$state_dir/state.json" >state.json.tmp
	mv state.json.tmp "$state_dir/state.json"
	rm "$state_dir/hoisted-placements.json"

	cd packages/app
	run aube list --json
	assert_success
	assert_output --partial "/vendor/modules/is-number"
}

@test "aube list --json expands a symlinked member linked by an aliased absolute path" {
	_skip_on_windows "ln -s does not create a symlink under Git Bash"
	cat >pnpm-workspace.yaml <<'YAML'
packages:
  - packages/*
YAML
	mkdir -p packages src/lib
	ln -s ../src/lib packages/lib
	echo '{ "name": "lib", "version": "1.0.0", "dependencies": { "is-number": "7.0.0" } }' >src/lib/package.json
	ln -s "$PWD" "$PWD.alias"
	echo "{ \"name\": \"root\", \"dependencies\": { \"lib\": \"link:$PWD.alias/packages/lib\" } }" >package.json
	run aube install
	assert_success

	aube list --json --depth=Infinity >out.json
	run node -e '
		const lib = require("./out.json")[0].dependencies.lib;
		if (lib.version !== "link:packages/lib") throw new Error("version: " + lib.version);
		if (!lib.dependencies || !lib.dependencies["is-number"]) throw new Error("not expanded");
	'
	assert_success
}
