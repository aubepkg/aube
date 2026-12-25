#!/usr/bin/env bats

# Settings that pnpm reads from pnpm-workspace.yaml. Each test checks what the
# command does, not what `aube config get` prints: that command reports YAML
# values even when the code behind a setting never loads the YAML.

bats_require_minimum_version 1.5.0

setup() {
	load 'test_helper/common_setup'
	_common_setup
}

teardown() {
	_common_teardown
}

_app() {
	echo '{"name":"app","version":"1.0.0","dependencies":{"is-odd":"^3.0.0"}}' >package.json
}

# A workspace with one package, `packages/app`. Extra root YAML on stdin.
_workspace() {
	mkdir -p packages/app
	echo '{"name":"root","version":"1.0.0","private":true}' >package.json
	echo '{"name":"app","version":"1.0.0"}' >packages/app/package.json
	{
		printf 'packages:\n  - packages/*\n'
		cat
	} >pnpm-workspace.yaml
}

_saved() {
	node -p "require('$1/package.json').dependencies['$2']"
}

# --- aube add ---

@test "workspace yaml catalogMode=strict saves catalog:" {
	local file root="$PWD"
	for file in pnpm-workspace.yaml aube-workspace.yaml; do
		mkdir "$root/$file.d"
		cd "$root/$file.d"
		echo '{"name":"app","version":"1.0.0"}' >package.json
		printf 'catalog:\n  is-odd: ^3.0.0\ncatalogMode: strict\n' >"$file"
		run aube add is-odd
		assert_success
		run _saved . is-odd
		assert_output "catalog:"
	done
}

@test "root workspace yaml catalogMode applies to packages, whose .npmrc wins" {
	_workspace <<-'YAML'
		catalog:
		  is-odd: ^3.0.0
		catalogMode: strict
	YAML
	mkdir packages/manual packages/filtered
	echo '{"name":"manual","version":"1.0.0"}' >packages/manual/package.json
	echo '{"name":"filtered","version":"1.0.0"}' >packages/filtered/package.json
	echo 'catalogMode=manual' >packages/manual/.npmrc

	cd packages/app
	run aube add is-odd
	assert_success
	cd ../manual
	run aube add is-odd
	assert_success
	cd ../..
	run aube add --filter filtered is-odd
	assert_success

	run _saved ./packages/app is-odd
	assert_output "catalog:"
	run _saved ./packages/filtered is-odd
	assert_output "catalog:"
	run _saved ./packages/manual is-odd
	assert_output "^3.0.1"
}

@test "root workspace yaml tag sets the dist-tag aube add uses in a package" {
	_workspace <<<'tag: nope'
	cd packages/app
	run aube add is-odd
	assert_failure
	assert_output --partial "nope"
}

@test "root workspace yaml minimumReleaseAge applies to aube add in a package" {
	_workspace <<-'YAML'
		minimumReleaseAge: 52560000
		minimumReleaseAgeStrict: true
	YAML
	cd packages/app
	run aube add is-odd
	assert_failure
	assert_output --partial "is older than 52560000 minute(s)"
	run cat package.json
	refute_output --partial "is-odd"
}

# --- resolution ---

@test "workspace yaml resolutionMode applies to install" {
	echo '{"name":"app","version":"1.0.0","dependencies":{"is-positive":"^3.0.0"}}' >package.json
	echo 'resolutionMode: lowest-direct' >pnpm-workspace.yaml
	run aube install
	assert_success
	run cat aube-lock.yaml
	assert_output --partial "is-positive@3.0.0"
}

@test "root workspace yaml resolutionMode applies to aube update in a package" {
	_workspace </dev/null
	echo '{"name":"app","version":"1.0.0","dependencies":{"is-positive":"^3.0.0"}}' >packages/app/package.json
	run aube install
	assert_success
	run cat aube-lock.yaml
	assert_output --partial "is-positive@3.1.0"

	echo 'resolutionMode: lowest-direct' >>pnpm-workspace.yaml
	cd packages/app
	run aube update
	assert_success
	run cat ../../aube-lock.yaml
	assert_output --partial "is-positive@3.0.0"
	refute_output --partial "is-positive@3.1.0"
}

@test "aube update in a package does not resolve root override paths from the package" {
	_workspace <<-'YAML'
		overrides:
		  is-odd: link:./vendor/is-odd
	YAML
	mkdir -p vendor/is-odd
	echo '{"name":"is-odd","version":"9.9.9"}' >vendor/is-odd/package.json
	echo '{"name":"app","version":"1.0.0","dependencies":{"is-odd":"^3.0.0"}}' >packages/app/package.json
	run aube install
	assert_success
	cd packages/app
	run aube update
	assert_success
	run _saved . is-odd
	assert_output "^3.0.1"
	run cat node_modules/is-odd/package.json
	assert_output --partial "9.9.9"
}

# Resolving an `exec:` dependency runs its generator.
_exec_dep() {
	cat >packages/app/gen.js <<-'JS'
		const fs = require('fs')
		fs.writeFileSync(process.env.GENERATOR_RAN, '')
		fs.writeFileSync(execEnv.buildDir + '/package.json', '{"name":"gen","version":"1.0.0"}')
	JS
	echo '{"name":"app","version":"1.0.0","dependencies":{"gen":"exec:./gen.js","is-odd":"^3.0.0"}}' >packages/app/package.json
	export GENERATOR_RAN="$PWD/generator-ran"
}

@test "aube update and remove run no exec: generator with --ignore-scripts" {
	_workspace </dev/null
	_exec_dep
	cd packages/app
	run aube update --ignore-scripts
	assert_failure
	assert_output --partial "scripts are disabled"
	assert_file_not_exists "$GENERATOR_RAN"
	run aube remove --ignore-scripts is-odd
	assert_failure
	assert_output --partial "scripts are disabled"
	assert_file_not_exists "$GENERATOR_RAN"
	# The refused removal is not saved, so it can be retried.
	run _saved . is-odd
	assert_output "^3.0.0"
}

@test "root workspace yaml ignoreScripts stops exec: generators in a package" {
	_workspace <<<"ignoreScripts: true"
	_exec_dep
	cd packages/app
	run aube update
	assert_failure
	assert_output --partial "scripts are disabled"
	assert_file_not_exists "$GENERATOR_RAN"
	cd ../..
	run aube dedupe
	assert_failure
	assert_output --partial "scripts are disabled"
	assert_file_not_exists "$GENERATOR_RAN"
}

@test "aube update still runs an allowed exec: generator" {
	_workspace </dev/null
	_exec_dep
	cd packages/app
	run aube update
	assert_file_exists "$GENERATOR_RAN"
}

# --- install checks ---

@test "workspace yaml engineStrict and nodeVersion fail a mismatched install" {
	echo '{"name":"app","version":"1.0.0","engines":{"node":">=18"}}' >package.json
	printf 'engineStrict: true\n' >pnpm-workspace.yaml
	run aube install
	assert_success
	printf 'engineStrict: true\nnodeVersion: 16.0.0\n' >pnpm-workspace.yaml
	run aube install
	assert_failure
	assert_output --partial "engine-strict"
}

@test "workspace yaml strictDepBuilds fails on unreviewed builds" {
	echo '{"name":"app","version":"1.0.0","dependencies":{"aube-test-builds-marker":"1.0.0"}}' >package.json
	echo 'strictDepBuilds: true' >pnpm-workspace.yaml
	run aube install
	assert_failure
	assert_output --partial "aube-test-builds-marker"
}

@test "workspace yaml requiredScripts fails when a script is missing" {
	_app
	printf 'requiredScripts:\n  - build\n' >pnpm-workspace.yaml
	run aube install
	assert_failure
	assert_output --partial "build"
}

@test "workspace yaml symlink=false warns that aube ignores it" {
	_app
	echo 'symlink: false' >pnpm-workspace.yaml
	run aube install
	assert_success
	assert_output --partial "symlink"
}

# --- layout ---

@test "workspace yaml enableModulesDir=false skips node_modules" {
	_app
	echo 'enableModulesDir: false' >pnpm-workspace.yaml
	run aube install
	assert_success
	assert_file_exists aube-lock.yaml
	assert_not_exists node_modules
}

@test "workspace yaml virtualStoreOnly skips top-level links" {
	_app
	echo 'virtualStoreOnly: true' >pnpm-workspace.yaml
	run aube install
	assert_success
	assert_exists node_modules/.aube/is-odd@3.0.1
	assert_not_exists node_modules/is-odd
}

@test "workspace yaml virtualStoreDirMaxLength shortens store names" {
	echo '{"name":"app","version":"1.0.0","dependencies":{"@testing-library/react":"14.0.0","react":"18.2.0","react-dom":"18.2.0"}}' >package.json
	echo 'virtualStoreDirMaxLength: 40' >pnpm-workspace.yaml
	run aube install
	assert_success
	run bash -c 'ls node_modules/.aube | awk "length > 40"'
	assert_output ""
}

@test "workspace yaml modulesCacheMaxAge=0 keeps old orphans" {
	_app
	echo 'modulesCacheMaxAge: 0' >pnpm-workspace.yaml
	run aube install
	assert_success
	mkdir -p node_modules/.aube/orphan@1.0.0/node_modules/orphan
	touch -t 202001010000 node_modules/.aube/orphan@1.0.0
	echo '{"name":"app","version":"1.0.0","dependencies":{"is-odd":"^3.0.0","is-number":"7.0.0"}}' >package.json
	run aube install
	assert_success
	assert_dir_exists node_modules/.aube/orphan@1.0.0
}

@test "workspace yaml recursiveInstall=false installs only the root" {
	_workspace <<<'recursiveInstall: false'
	echo '{"name":"app","version":"1.0.0","dependencies":{"is-odd":"3.0.1"}}' >packages/app/package.json
	run aube install
	assert_success
	assert_not_exists packages/app/node_modules
}

@test "workspace yaml preferSymlinkedExecutables and extendNodePath shape bins" {
	_skip_on_windows "bins are always shims on Windows"
	echo '{"name":"app","version":"1.0.0","dependencies":{"semver":"7.7.4"}}' >package.json
	echo 'extendNodePath: false' >pnpm-workspace.yaml
	run aube install
	assert_success
	run grep NODE_PATH node_modules/.bin/semver
	assert_failure
	assert [ ! -L node_modules/.bin/semver ]

	rm -rf node_modules
	echo 'preferSymlinkedExecutables: true' >pnpm-workspace.yaml
	run aube install
	assert_success
	assert [ -L node_modules/.bin/semver ]
}

# --- scripts ---

@test "root workspace yaml script settings apply in the root and in packages" {
	_workspace <<-'YAML'
		enablePrePostScripts: false
		shellEmulator: true
		unsafePerm: false
	YAML
	local scripts='"scripts":{"prebuild":"echo PRE-RAN","build":"node -p \"[process.env.npm_config_shell_emulator,process.env.npm_config_unsafe_perm].join()\""}'
	echo "{\"name\":\"root\",\"version\":\"1.0.0\",$scripts}" >package.json
	echo "{\"name\":\"app\",\"version\":\"1.0.0\",$scripts}" >packages/app/package.json
	local dir
	for dir in . packages/app; do
		run aube -C "$dir" run build
		assert_success
		assert_line "true,false"
		refute_output --partial "PRE-RAN"
	done
}

@test "root workspace yaml verifyDepsBeforeRun applies in the root and in packages" {
	_workspace <<<'verifyDepsBeforeRun: error'
	echo '{"name":"app","version":"1.0.0","scripts":{"ok":"echo ok"}}' >packages/app/package.json
	cp packages/app/package.json package.json
	local dir
	for dir in . packages/app; do
		run aube -C "$dir" run ok
		assert_failure
		assert_output --partial "dependencies need install before run"
	done
}

@test "workspace yaml optimisticRepeatInstall=false always reports stale" {
	echo '{"name":"app","version":"1.0.0","scripts":{"ok":"echo ok"},"dependencies":{"is-odd":"3.0.1"}}' >package.json
	printf 'optimisticRepeatInstall: false\nverifyDepsBeforeRun: error\n' >pnpm-workspace.yaml
	run aube install
	assert_success
	run aube run ok
	assert_failure
	assert_output --partial "optimisticRepeatInstall=false"
}

# --- network ---

@test "root workspace yaml fetchRetries applies in a package" {
	_workspace <<<'fetchRetries: 0'
	cat >server.cjs <<-'JS'
		const fs = require("fs");
		require("http")
		  .createServer((req, res) => {
		    fs.appendFileSync("requests", req.url + "\n");
		    res.writeHead(500).end();
		  })
		  .listen(0, "127.0.0.1", function () {
		    fs.writeFileSync("port", String(this.address().port));
		  });
	JS
	node server.cjs 3>&- &
	local server=$! _
	for _ in $(seq 50); do
		[ -s port ] && break
		sleep 0.1
	done
	cd packages/app
	AUBE_FETCH_RETRY_MINTIMEOUT=10 AUBE_FETCH_RETRY_MAXTIMEOUT=10 AUBE_DISABLE_REQUEST_HEDGING=1 \
		run aube view is-odd --registry="http://127.0.0.1:$(cat ../../port)/"
	kill "$server"
	assert_failure
	run grep -c . ../../requests
	assert_output "1"
}

@test "root workspace yaml updateNotifier=false hides the update notice" {
	_workspace <<<'updateNotifier: true'
	unset AUBE_NO_UPDATE_CHECK
	mkdir -p "$XDG_CACHE_HOME/aube"
	echo "{\"checked_at\":$(date +%s),\"latest\":\"999.0.0\"}" >"$XDG_CACHE_HOME/aube/update-check.json"
	run aube -C packages/app --version
	assert_success
	assert_output --partial "999.0.0 is available"
	sed -i.bak 's/updateNotifier: true/updateNotifier: false/' pnpm-workspace.yaml
	run aube -C packages/app --version
	assert_success
	refute_output --partial "999.0.0"
}

# --- startup: resolved before any command runs ---

# A workspace whose package prints the color variables it was started with.
# Root YAML on stdin, as for `_workspace`.
_startup_workspace() {
	_workspace
	# shellcheck disable=SC2016
	echo '{"name":"app","version":"1.0.0","scripts":{"say":"echo NO_COLOR=$NO_COLOR FORCE_COLOR=$FORCE_COLOR"}}' >packages/app/package.json
	unset NO_COLOR FORCE_COLOR CLICOLOR_FORCE
	# A developer's own overrides would outrank the YAML.
	local name
	for name in COLOR LOGLEVEL USE_STDERR MANAGE_PACKAGE_MANAGER_VERSIONS; do
		unset "AUBE_$name" "NPM_CONFIG_$name" "npm_config_$(echo "$name" | tr '[:upper:]' '[:lower:]')"
	done
}

# Pin the workspace to an "installed" aube 9.9.9 that only announces itself.
_pin_fake_aube() {
	local dir="$XDG_DATA_HOME/mise/installs/aube/9.9.9"
	mkdir -p "$dir"
	printf '#!/bin/sh\necho SWITCHED\n' >"$dir/aube"
	chmod +x "$dir/aube"
	echo '{"name":"root","version":"1.0.0","private":true,"packageManager":"aube@9.9.9"}' >package.json
}

@test "workspace yaml managePackageManagerVersions=false disables switching" {
	_skip_on_windows "the fake aube is a shell script"
	_startup_workspace <<<'managePackageManagerVersions: false'
	_pin_fake_aube
	local dir
	for dir in . packages/app; do
		run aube -C "$dir" --version
		assert_success
		refute_output --partial "SWITCHED"
	done

	# The package's own .npmrc and the environment both beat the root YAML.
	echo 'managePackageManagerVersions=true' >packages/app/.npmrc
	run aube -C packages/app --version
	assert_output "SWITCHED"
	run aube -C . --version
	refute_output --partial "SWITCHED"
	AUBE_MANAGE_PACKAGE_MANAGER_VERSIONS=true run aube -C . --version
	assert_output "SWITCHED"
}

@test "aube-workspace.yaml managePackageManagerVersions=false disables switching" {
	_skip_on_windows "the fake aube is a shell script"
	_startup_workspace </dev/null
	_pin_fake_aube
	run aube --version
	assert_output "SWITCHED"
	mv pnpm-workspace.yaml aube-workspace.yaml
	echo 'managePackageManagerVersions: false' >>aube-workspace.yaml
	run aube --version
	assert_success
	refute_output --partial "SWITCHED"
}

@test "root workspace yaml color applies in a package with the usual precedence" {
	_startup_workspace <<<'color: always'
	cd packages/app
	# User config loses to the YAML.
	echo 'color=never' >"$HOME/.npmrc"
	run aube run say
	assert_success
	assert_line "NO_COLOR= FORCE_COLOR=1"

	echo 'color=never' >.npmrc
	run aube run say
	assert_line "NO_COLOR=1 FORCE_COLOR="
	AUBE_COLOR=always run aube run say
	assert_line "NO_COLOR= FORCE_COLOR=1"
	AUBE_COLOR=always run aube --no-color run say
	assert_line "NO_COLOR=1 FORCE_COLOR="
}

@test "root workspace yaml loglevel applies in a package with the usual precedence" {
	_startup_workspace <<<'loglevel: silent'
	cd packages/app
	# `config set` prints a confirmation on stderr unless aube is silenced.
	echo 'loglevel=warn' >"$HOME/.npmrc"
	run --separate-stderr aube config set probe value
	assert_success
	assert [ -z "$stderr" ]

	AUBE_LOGLEVEL=warn run --separate-stderr aube config set probe value
	assert [ -n "$stderr" ]
	run --separate-stderr aube --loglevel warn config set probe value
	assert [ -n "$stderr" ]
	echo 'loglevel=warn' >.npmrc
	run --separate-stderr aube config set probe value
	assert [ -n "$stderr" ]
}

@test "workspace yaml loglevel silent keeps the stderr of a pinned aube version" {
	_skip_on_windows "the fake aube is a shell script"
	_startup_workspace <<<'loglevel: silent'
	_pin_fake_aube
	printf '#!/bin/sh\necho from-pinned >&2\n' >"$XDG_DATA_HOME/mise/installs/aube/9.9.9/aube"
	run --separate-stderr aube --version
	assert_success
	assert_equal "$stderr" "from-pinned"
}

@test "root workspace yaml useStderr applies in a package with the usual precedence" {
	_startup_workspace <<<'useStderr: true'
	cd packages/app
	echo 'useStderr=false' >"$HOME/.npmrc"
	run --separate-stderr aube run say
	assert_success
	assert_output ""
	assert [ -n "$stderr" ]

	AUBE_USE_STDERR=false run --separate-stderr aube run say
	assert_output --partial "NO_COLOR="
	echo 'useStderr=false' >.npmrc
	run --separate-stderr aube run say
	assert_output --partial "NO_COLOR="
}

@test "startup settings follow -C and --workspace-root" {
	_startup_workspace <<<'color: always'
	# shellcheck disable=SC2016
	echo '{"name":"root","version":"1.0.0","private":true,"scripts":{"say":"echo FORCE_COLOR=$FORCE_COLOR"}}' >package.json
	echo 'color=never' >packages/app/.npmrc
	run aube -C packages/app run say
	assert_success
	assert_line "NO_COLOR=1 FORCE_COLOR="
	run aube -C packages/app --workspace-root run say
	assert_success
	assert_line "FORCE_COLOR=1"

	# A relative -C that climbs out of an unrelated workspace.
	mkdir -p other/nested
	echo '{"name":"other","version":"1.0.0"}' >other/package.json
	echo 'color: never' >other/pnpm-workspace.yaml
	rm packages/app/.npmrc
	cd other/nested
	run aube -C ../../packages/app run say
	assert_success
	assert_line "NO_COLOR= FORCE_COLOR=1"
}

@test "--ignore-workspace keeps the root yaml out of startup settings" {
	_startup_workspace <<-'YAML'
		color: always
		useStderr: true
		loglevel: silent
	YAML
	cd packages/app
	run --separate-stderr aube run say
	assert_success
	assert_output ""
	assert_regex "$stderr" "FORCE_COLOR=1"

	run --separate-stderr aube --ignore-workspace run say
	assert_success
	assert_output --partial "NO_COLOR= FORCE_COLOR="
	refute_output --partial "FORCE_COLOR=1"
	run --separate-stderr aube --ignore-workspace config set probe value
	assert [ -n "$stderr" ]
}

@test "an absolute -C reads startup settings when the launch directory is gone" {
	_skip_on_windows "Windows does not delete a directory in use"
	_startup_workspace <<<'color: always'
	local app="$PWD/packages/app"
	mkdir gone
	cd gone
	rmdir ../gone
	run aube -C "$app" run say
	assert_success
	assert_line "NO_COLOR= FORCE_COLOR=1"
}

@test "aube config get in a package reports the root workspace yaml" {
	_startup_workspace <<<'loglevel: silent'
	echo 'loglevel=warn' >"$HOME/.npmrc"
	cd packages/app
	run aube config get loglevel
	assert_output "silent"
	run aube --ignore-workspace config get loglevel
	assert_output "warn"
	echo 'loglevel=error' >.npmrc
	run aube config get loglevel
	assert_output "error"
}

@test "aube config set --local overrides an .npmrc value that would shadow the yaml" {
	_startup_workspace </dev/null
	echo '{"name":"root","version":"1.0.0","scripts":{"say":"echo hi"}}' >package.json
	cp pnpm-workspace.yaml "$BATS_TEST_TMPDIR/yaml"
	# The BOM and the continued line are read the way startup reads them.
	printf '\357\273\277use-stderr=false\n//r.example/:_authToken=abc\\\ncolor=never\n' >.npmrc
	cp .npmrc "$BATS_TEST_TMPDIR/npmrc"
	run aube config set --local useStderr true
	assert_success
	assert_file_contains .config/aube/config.toml "useStderr = true"
	run --separate-stderr aube run say
	assert_success
	assert_output ""
	assert_regex "$stderr" "hi"
	run cmp .npmrc "$BATS_TEST_TMPDIR/npmrc"
	assert_success
	run cmp pnpm-workspace.yaml "$BATS_TEST_TMPDIR/yaml"
	assert_success
}

@test "aube config set --local keeps using the yaml when .npmrc does not shadow it" {
	_startup_workspace </dev/null
	# use-stderr is only part of a continued token here; the yaml outranks .npmrc
	# for minimumReleaseAge.
	printf '//r.example/:_authToken=abc\\\nuse-stderr=false\nminimum-release-age=5\n' >.npmrc
	cp .npmrc "$BATS_TEST_TMPDIR/npmrc"
	run aube config set --local useStderr true
	assert_success
	run aube config set --local minimumReleaseAge 7
	assert_success
	run cat pnpm-workspace.yaml
	assert_line "useStderr: true"
	assert_line "minimumReleaseAge: 7"
	run cmp .npmrc "$BATS_TEST_TMPDIR/npmrc"
	assert_success
}

@test "aube config set --local writes yaml-first settings to the yaml next to a config.toml" {
	_startup_workspace <<<$'minimumReleaseAge: 0\nminimumReleaseAgeStrict: true'
	mkdir -p .config/aube
	echo 'color = "never"' >.config/aube/config.toml
	run aube config set --local minimumReleaseAge 52560000
	assert_success
	run grep minimumReleaseAge: pnpm-workspace.yaml
	assert_output "minimumReleaseAge: 52560000"
	run cat .config/aube/config.toml
	assert_output 'color = "never"'
	cd packages/app
	run aube add is-odd
	assert_failure
	assert_output --partial "is older than 52560000 minute(s)"
}
