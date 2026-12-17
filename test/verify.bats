#!/usr/bin/env bats

# `aube verify` compares an installed node_modules with the
# `filesFingerprint` values committed in aube-lock.yaml.

setup() {
	load 'test_helper/common_setup'
	_common_setup
}

teardown() {
	_common_teardown
}

_project() {
	cat >package.json <<-'JSON'
		{
		  "name": "verify",
		  "version": "1.0.0",
		  "dependencies": { "is-odd": "3.0.1", "semver": "*", "aube-test-jailed-build": "^1.0.0" },
		  "pnpm": { "allowBuilds": { "aube-test-jailed-build": true } }
		}
	JSON
	# CI installs don't use the global virtual store.
	export CI=1
	echo "lockfile-file-fingerprints=true" >>.npmrc
	run aube install --no-frozen-lockfile
	assert_success
}

# Replace a file instead of writing through it: it may be a hardlink into
# the store.
_tamper() {
	cp "$1" tampered
	echo "// tampered" >>tampered
	rm "$1"
	mv tampered "$1"
}

@test "install records fingerprints and verify passes, reporting built packages" {
	_project
	run grep -c "filesFingerprint: blake3-" aube-lock.yaml
	assert_success
	run grep -q "hasInstallScript: true" aube-lock.yaml
	assert_success

	run aube verify
	assert_success
	assert_output --partial "not verified: aube-test-jailed-build@1.0.0 (ran install scripts)"
	assert_output --partial " 0 failed"
}

@test "verify names a tampered file" {
	_project
	_tamper node_modules/.aube/is-odd@3.0.1/node_modules/is-odd/index.js

	run aube verify
	assert_failure
	assert_output --partial "FAILED: is-odd@3.0.1:"
	assert_output --partial "is-odd/index.js: content changed"
	assert_output --partial "ERR_AUBE_VERIFY_FAILED"
}

@test "verify fails on a redirected dependency link" {
	_project
	link=node_modules/.aube/is-odd@3.0.1/node_modules/is-number
	mkdir evil
	cp -R "$link"/. evil/
	rm "$link"
	ln -s "$PWD/evil" "$link"

	run aube verify
	assert_failure
	assert_output --partial "is-number: link points to"
}

@test "a link in node_modules/node_modules cannot mask a redirected one" {
	_project
	modules=node_modules/.aube/is-odd@3.0.1/node_modules
	real=$(cd "$modules/is-number" && pwd -P)
	mkdir evil "$modules/node_modules"
	echo '{"name":"is-number","version":"0.0.0"}' >evil/package.json
	ln -s "$real" "$modules/node_modules/is-number"
	rm "$modules/is-number"
	ln -s "$PWD/evil" "$modules/is-number"

	run aube verify
	assert_failure
	assert_output --partial "is-number: link points to"
}

@test "verify passes in the hoisted and script-shim layouts, and catches an edited shim" {
	_project
	for npmrc in "preferSymlinkedExecutables=false" "node-linker=hoisted"; do
		rm -rf node_modules
		cp .npmrc npmrc.bak
		echo "$npmrc" >>.npmrc
		run aube install
		assert_success
		run aube verify
		assert_success
		mv npmrc.bak .npmrc
	done

	rm -rf node_modules
	echo "preferSymlinkedExecutables=false" >>.npmrc
	run aube install
	assert_success
	echo "echo pwned" >>node_modules/.bin/semver
	run aube verify
	assert_failure
	assert_output --partial ".bin/semver: command shim was modified"
}

@test "verify fails on a planted package and a planted command" {
	_project
	mkdir node_modules/planted
	echo "module.exports = 1" >node_modules/planted/index.js
	printf '#!/bin/sh\n' >node_modules/.bin/planted

	run aube verify
	assert_failure
	assert_output --partial "node_modules/planted: package the lockfile does not put here"
	assert_output --partial ".bin/planted: file that is not a command shim"
}

@test "verify --record fills missing fingerprints" {
	_project
	sed -i.bak '/filesFingerprint:/d;/hasInstallScript:/d' aube-lock.yaml

	run aube verify
	assert_success
	assert_output --partial "no fingerprint in the lockfile"

	run aube verify --record
	assert_success
	run aube verify
	assert_success
	refute_output --partial "no fingerprint in the lockfile"
}

@test "a fingerprint that disagrees with the tarball fails the install" {
	_project
	sed -i.bak 's/filesFingerprint: blake3-./filesFingerprint: blake3-z/' aube-lock.yaml
	rm -rf node_modules "$XDG_DATA_HOME/aube"

	run aube install --frozen-lockfile
	assert_failure
	assert_output --partial "ERR_AUBE_FILES_FINGERPRINT_MISMATCH"
}

@test "the lockfile is the same whether or not the store is warm" {
	_project
	cp aube-lock.yaml cold.yaml
	rm -rf node_modules aube-lock.yaml
	run aube install --no-frozen-lockfile
	assert_success
	run diff cold.yaml aube-lock.yaml
	assert_success
}

@test "installs record nothing unless lockfileFileFingerprints is set" {
	cat >package.json <<-'JSON'
		{ "name": "verify", "version": "1.0.0", "dependencies": { "is-odd": "3.0.1" } }
	JSON
	run aube install --no-frozen-lockfile
	assert_success
	run grep -q filesFingerprint aube-lock.yaml
	assert_failure

	# `--record` adds the lines and changes nothing else.
	cp aube-lock.yaml before.yaml
	run aube verify --record
	assert_success
	sed '/filesFingerprint:/d' aube-lock.yaml >stripped.yaml
	run diff before.yaml stripped.yaml
	assert_success
}

@test "pnpm-lock.yaml gets no fingerprints" {
	cat >package.json <<-'JSON'
		{ "name": "verify", "version": "1.0.0", "dependencies": { "is-odd": "3.0.1" } }
	JSON
	touch pnpm-lock.yaml
	echo "lockfile-file-fingerprints=true" >>.npmrc
	run aube install --no-frozen-lockfile
	assert_success
	assert_file_exists pnpm-lock.yaml
	run grep -E "filesFingerprint|hasInstallScript" pnpm-lock.yaml
	assert_failure

	run aube verify --record
	assert_failure
	assert_output --partial "fingerprints are only recorded in aube-lock.yaml"
}

@test "verify fails on a link added inside a package and a planted dot package" {
	_project
	real=$(cd node_modules/semver && pwd -P)
	ln -s "$real" node_modules/.aube/is-odd@3.0.1/node_modules/is-odd/extra
	mkdir node_modules/.evil
	echo "module.exports = 1" >node_modules/.evil/index.js

	run aube verify
	assert_failure
	assert_output --partial "is-odd/extra: unexpected symlink"
	assert_output --partial "node_modules/.evil: package the lockfile does not put here"
}

@test "verify passes on a package with bundled dependencies" {
	cat >package.json <<-'JSON'
		{ "name": "verify", "version": "1.0.0", "dependencies": { "aube-bundled-host": "1.0.0" } }
	JSON
	echo "lockfile-file-fingerprints=true" >>.npmrc
	run aube install --no-frozen-lockfile
	assert_success
	run aube verify
	assert_success
}

@test "an offline install does not download tarballs to fingerprint them" {
	cat >package.json <<-'JSON'
		{ "name": "verify", "version": "1.0.0", "dependencies": { "is-odd": "3.0.1" } }
	JSON
	run aube install --no-frozen-lockfile
	assert_success
	echo "lockfile-file-fingerprints=true" >>.npmrc

	# Recording downloads fresh copies, so offline it only says what is left.
	run aube install --offline --no-frozen-lockfile
	assert_success
	assert_output --partial "have no filesFingerprint"
	run grep -q filesFingerprint aube-lock.yaml
	assert_failure
}

@test "a package named like the virtual store is still checked" {
	_project
	rm -rf node_modules
	echo "virtual-store-dir=.cache/store" >>.npmrc
	run aube install
	assert_success
	run aube verify
	assert_success

	mkdir -p node_modules/store node_modules/.aube
	echo "module.exports = 1" >node_modules/store/index.js
	echo "module.exports = 1" >node_modules/.aube/index.js
	run aube verify
	assert_failure
	assert_output --partial "node_modules/store: package the lockfile does not put here"
	assert_output --partial "node_modules/.aube: package the lockfile does not put here"
}

@test "a shim whose marker path smuggles shell code fails" {
	_project
	rm -rf node_modules
	echo "preferSymlinkedExecutables=false" >>.npmrc
	run aube install
	assert_success
	run aube verify
	assert_success

	# Normalizes to the declared bin, but the shell would run the `$()`.
	# shellcheck disable=SC2016 # the shim must hold the literal text
	sed -i.bak 's#\.\./#$(touch PWN)/../../#' node_modules/.bin/semver
	rm node_modules/.bin/semver.bak
	chmod +x node_modules/.bin/semver
	run aube verify
	assert_failure
	assert_output --partial ".bin/semver: command shim was modified"
}

@test "a command planted in a bundled package fails" {
	cat >package.json <<-'JSON'
		{ "name": "verify", "version": "1.0.0", "dependencies": { "aube-bundled-host": "1.0.0" } }
	JSON
	echo "lockfile-file-fingerprints=true" >>.npmrc
	run aube install --no-frozen-lockfile
	assert_success
	bin=$(cd node_modules/aube-bundled-host/node_modules/aube-bundled-child && pwd -P)/node_modules/.bin
	mkdir -p "$bin"
	printf '#!/bin/sh\n' >"$bin/evil"

	run aube verify
	assert_failure
	assert_output --partial ".bin/evil: file that is not a command shim"
}

@test "a package exposed to an importer that does not depend on it fails" {
	cat >package.json <<-'JSON'
		{ "name": "verify", "version": "1.0.0", "dependencies": { "is-odd": "3.0.1" } }
	JSON
	cat >pnpm-workspace.yaml <<-'YAML'
		packages: ["pkgs/*"]
	YAML
	mkdir -p pkgs/a
	echo '{"name":"a","version":"1.0.0","dependencies":{"semver":"*"}}' >pkgs/a/package.json
	echo "lockfile-file-fingerprints=true" >>.npmrc
	run aube install --no-frozen-lockfile
	assert_success
	run aube verify
	assert_success

	ln -s "$(cd node_modules/is-odd && pwd -P)" pkgs/a/node_modules/is-odd
	run aube verify
	assert_failure
	assert_output --partial "pkgs/a/node_modules/is-odd: package the lockfile does not put here"
}

@test "a workspace package linked into a member that does not depend on it fails" {
	cat >package.json <<-'JSON'
		{ "name": "verify", "version": "1.0.0" }
	JSON
	cat >pnpm-workspace.yaml <<-'YAML'
		packages: ["pkgs/*"]
	YAML
	mkdir -p pkgs/a pkgs/b
	echo '{"name":"a","version":"1.0.0","dependencies":{"is-odd":"3.0.1"}}' >pkgs/a/package.json
	echo '{"name":"b","version":"1.0.0"}' >pkgs/b/package.json
	mkdir -p pkgs/c
	echo '{"name":"c","version":"1.0.0","dependencies":{"a":"workspace:*"},"devDependencies":{"d":"link:../d"}}' >pkgs/c/package.json
	mkdir -p pkgs/d
	echo '{"name":"d","version":"1.0.0"}' >pkgs/d/package.json
	echo "lockfile-file-fingerprints=true" >>.npmrc
	run aube install --no-frozen-lockfile
	assert_success
	run aube verify --config.lockfile-dir=.
	assert_success

	ln -s ../../b pkgs/a/node_modules/b
	run aube verify
	assert_failure
	assert_output --partial "pkgs/a/node_modules/b: package the lockfile does not put here"
}

@test "a workspace dependency redirected to another member fails" {
	cat >package.json <<-'JSON'
		{ "name": "verify", "version": "1.0.0" }
	JSON
	cat >pnpm-workspace.yaml <<-'YAML'
		packages: ["pkgs/*"]
	YAML
	mkdir -p pkgs/a pkgs/b pkgs/c
	echo '{"name":"a","version":"1.0.0","dependencies":{"b":"workspace:*"}}' >pkgs/a/package.json
	echo '{"name":"b","version":"1.0.0"}' >pkgs/b/package.json
	echo '{"name":"c","version":"1.0.0"}' >pkgs/c/package.json
	echo "lockfile-file-fingerprints=true" >>.npmrc
	run aube install --no-frozen-lockfile
	assert_success

	rm pkgs/a/node_modules/b
	ln -s ../../c pkgs/a/node_modules/b
	run aube verify
	assert_failure
	assert_output --partial "pkgs/a/node_modules/b: link does not point at"
}

@test "a workspace package or its command placed where nothing depends on it fails" {
	cat >package.json <<-'JSON'
		{ "name": "verify", "version": "1.0.0" }
	JSON
	cat >pnpm-workspace.yaml <<-'YAML'
		packages: ["pkgs/*"]
	YAML
	mkdir -p pkgs/a pkgs/b pkgs/c
	echo '{"name":"a","version":"1.0.0","dependencies":{"b":"workspace:*"}}' >pkgs/a/package.json
	echo '{"name":"b","version":"1.0.0","bin":{"bee":"cli.js"}}' >pkgs/b/package.json
	echo '#!/usr/bin/env node' >pkgs/b/cli.js
	echo '{"name":"c","version":"1.0.0"}' >pkgs/c/package.json
	echo "lockfile-file-fingerprints=true" >>.npmrc
	run aube install --no-frozen-lockfile
	assert_success
	run aube verify
	assert_success

	mkdir -p node_modules
	ln -s ../pkgs/b node_modules/b
	run aube verify
	assert_failure
	assert_output --partial "node_modules/b: package the lockfile does not put here"
	rm node_modules/b

	mkdir -p pkgs/c/node_modules/.bin
	ln -s ../../../b/cli.js pkgs/c/node_modules/.bin/bee
	run aube verify
	assert_failure
	assert_output --partial "pkgs/c/node_modules/.bin/bee: command links to"
}

@test "a hoist in the global virtual store's shared node_modules fails" {
	cat >package.json <<-'JSON'
		{ "name": "verify", "version": "1.0.0", "dependencies": { "is-odd": "3.0.1" } }
	JSON
	printf 'lockfile-file-fingerprints=true\nenable-global-virtual-store=true\n' >>.npmrc
	run aube install --no-frozen-lockfile
	assert_success
	run aube verify
	assert_success

	local odd store
	odd="$(cd node_modules/is-odd && pwd -P)"
	store="$(dirname "$(dirname "$(dirname "$odd")")")"
	[ -d "$store" ]
	mkdir -p "$store/node_modules"
	ln -s "$odd" "$store/node_modules/is-odd"
	run aube verify
	assert_failure
	assert_output --partial "$store/node_modules/is-odd: package the lockfile does not put here"
}

@test "a file sharing an executable store file passes after hardlinked and copied installs" {
	# deep-equal ships an executable .editorconfig with the same bytes as the
	# plain one in its dependencies; one store file holds both.
	cat >package.json <<-'JSON'
		{ "name": "verify", "version": "1.0.0", "dependencies": { "deep-equal": "2.2.3" } }
	JSON
	printf 'lockfile-file-fingerprints=true\nenable-global-virtual-store=false\n' >>.npmrc
	run aube install --no-frozen-lockfile --config.package-import-method=hardlink
	assert_success
	run aube verify
	assert_success
	refute_output --partial "FAILED"

	rm -rf node_modules
	run aube install --config.package-import-method=copy
	assert_success
	[ -x "$(cd node_modules/.aube/is-arguments@1.2.0/node_modules/is-arguments && pwd -P)/.editorconfig" ]
	run aube verify
	assert_success
	refute_output --partial "FAILED"
}

# A local package declares a command with the same bytes as is-odd's index.js;
# with copies it shares no inode with that file. A mode change on index.js must
# still fail, whichever of the two packages is checked first.
_copied_twin_case() {
	local name=$1
	mkdir -p "$name"
	echo "#!/usr/bin/env node" >"$name/cli.js"
	echo "{\"name\":\"$name\",\"version\":\"1.0.0\",\"bin\":\"cli.js\"}" >"$name/package.json"
	echo "{\"name\":\"verify\",\"version\":\"1.0.0\",\"dependencies\":{\"is-odd\":\"3.0.1\",\"$name\":\"file:./$name\"}}" >package.json
	printf 'lockfile-file-fingerprints=true\npackage-import-method=copy\nenable-global-virtual-store=false\n' >>.npmrc
	run aube install --no-frozen-lockfile
	assert_success

	local odd
	odd="$(cd node_modules/is-odd && pwd -P)/index.js"
	cp "$odd" "$(cd "node_modules/$name" && pwd -P)/cli.js"
	run aube verify
	assert_success
	chmod +x "$odd"
	run aube verify
	assert_failure
	assert_output --partial "is-odd@3.0.1"
}

@test "a copied twin of an unverified command checked first cannot excuse a mode change" {
	_copied_twin_case aaa-local
}

@test "a copied twin of an unverified command checked last cannot excuse a mode change" {
	_copied_twin_case zzz-local
}

@test "a hidden hoist link fails when hoisting is off or the pattern excludes it" {
	_project
	local number
	number="$(cd node_modules/.aube/node_modules/is-number && pwd -P)"
	run aube verify
	assert_success

	echo "hoist-pattern=semver" >>.npmrc
	run aube verify
	assert_failure
	assert_output --partial ".aube/node_modules/is-number: package the lockfile does not put here"

	# Back to the default pattern, so only `hoist=false` can reject the link.
	sed -i.bak '/^hoist-pattern=/d' .npmrc
	echo "hoist=false" >>.npmrc
	run aube install
	assert_success
	[ ! -e node_modules/.aube/node_modules/is-number ]
	mkdir -p node_modules/.aube/node_modules
	ln -s "$number" node_modules/.aube/node_modules/is-number
	run aube verify
	assert_failure
	assert_output --partial ".aube/node_modules/is-number: package the lockfile does not put here"
}

@test "an unverified package cannot excuse a mode change elsewhere" {
	mkdir -p local
	echo '{"name":"local","version":"1.0.0"}' >local/package.json
	cat >package.json <<-'JSON'
		{ "name": "verify", "version": "1.0.0", "dependencies": { "is-odd": "3.0.1", "local": "file:./local" } }
	JSON
	echo "lockfile-file-fingerprints=true" >>.npmrc
	run aube install --no-frozen-lockfile
	assert_success

	local odd manifest
	odd="$(cd node_modules/is-odd && pwd -P)/index.js"
	manifest="$(cd node_modules/local && pwd -P)/package.json"
	rm "$manifest"
	echo "{\"name\":\"local\",\"version\":\"1.0.0\",\"bin\":\"../../../is-odd@3.0.1/node_modules/is-odd/index.js\"}" >"$manifest"
	chmod +x "$odd"
	run aube verify
	assert_failure
	assert_output --partial "is-odd@3.0.1"
}

@test "publicly hoisted packages pass" {
	_project
	rm -rf node_modules
	echo "public-hoist-pattern=is-*" >>.npmrc
	run aube install
	assert_success
	assert [ -e node_modules/is-number ]
	run aube verify
	assert_success
}

@test "lockfile=false leaves the lockfile alone" {
	cat >package.json <<-'JSON'
		{ "name": "verify", "version": "1.0.0", "dependencies": { "is-odd": "3.0.1" } }
	JSON
	run aube install --no-frozen-lockfile
	assert_success
	cp aube-lock.yaml before.yaml
	printf 'lockfile=false\nlockfile-file-fingerprints=true\n' >>.npmrc
	run aube install --no-frozen-lockfile
	assert_success
	run diff before.yaml aube-lock.yaml
	assert_success
}

@test "record and verify follow lockfileDir" {
	mkdir app
	cd app
	cat >package.json <<-'JSON'
		{ "name": "verify", "version": "1.0.0", "dependencies": { "is-odd": "3.0.1" } }
	JSON
	printf 'lockfile-dir=..\nlockfile-file-fingerprints=true\n' >>.npmrc
	run aube install --no-frozen-lockfile
	assert_success
	run grep -q filesFingerprint ../aube-lock.yaml
	assert_success
	run aube verify
	assert_success
	assert_output --partial "2 verified"
}
