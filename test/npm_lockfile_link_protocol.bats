#!/usr/bin/env bats

bats_require_minimum_version 1.5.0

setup() {
	load 'test_helper/common_setup'
	_common_setup
}

teardown() {
	_common_teardown
}

# `linked` declares a dependency the registry doesn't have: `link:` must
# neither install it nor expect the lockfile to record it.
_local_targets() {
	mkdir -p vendor/dep vendor/linked vendor/tb/package
	echo '{"name":"dep","version":"1.0.0"}' >vendor/dep/package.json
	echo '{"name":"linked","version":"1.0.0","dependencies":{"aube-no-such-package":"1.0.0"}}' >vendor/linked/package.json
	echo '{"name":"tb","version":"1.0.0"}' >vendor/tb/package/package.json
	tar czf vendor/tb.tgz -C vendor/tb package
}

_empty_npm_lockfile() {
	echo "{\"name\":\"$1\",\"version\":\"1.0.0\",\"lockfileVersion\":3,\"requires\":true,\"packages\":{\"\":{\"name\":\"$1\",\"version\":\"1.0.0\"}}}" >"$2"
}

@test "npm lockfile: frozen install keeps a link: dependency" {
	_local_targets
	echo '{"name":"root","version":"1.0.0","dependencies":{"linked":"link:./vendor/linked"}}' >package.json
	_empty_npm_lockfile root package-lock.json

	run aube install
	assert_success
	run grep -c '"node_modules/linked"' package-lock.json
	assert_output 1

	rm -rf node_modules
	run aube install --frozen-lockfile
	assert_success
	assert_link_exists node_modules/linked
}

@test "npm lockfile: shared workspace frozen install ignores a link: target's dependencies" {
	_local_targets
	mkdir app
	echo '{"name":"root","version":"1.0.0"}' >package.json
	printf 'packages:\n  - app\n' >pnpm-workspace.yaml
	echo '{"name":"app","version":"1.0.0","dependencies":{"linked":"link:../vendor/linked"}}' >app/package.json
	_empty_npm_lockfile root package-lock.json

	run aube install
	assert_success

	rm -rf node_modules app/node_modules
	run aube install --frozen-lockfile
	assert_success
	assert_link_exists app/node_modules/linked
}

@test "sharedWorkspaceLockfile=false: npm member lockfile with file: and link: passes a frozen install" {
	_local_targets
	mkdir web
	echo '{"name":"root","version":"1.0.0"}' >package.json
	printf 'packages:\n  - web\nsharedWorkspaceLockfile: false\n' >pnpm-workspace.yaml
	echo '{"name":"web","version":"1.0.0","dependencies":{"dep":"file:../vendor/dep","linked":"link:../vendor/linked","tb":"file:../vendor/tb.tgz"}}' >web/package.json
	_empty_npm_lockfile root package-lock.json
	_empty_npm_lockfile web web/package-lock.json

	run aube install
	assert_success
	run grep -c '"node_modules/linked"' web/package-lock.json
	assert_output 1
	cp web/package-lock.json expected-lock.json

	rm -rf node_modules web/node_modules
	run aube install --frozen-lockfile
	assert_success
	assert_link_exists web/node_modules/dep
	assert_link_exists web/node_modules/linked
	assert_link_exists web/node_modules/tb

	run aube install --no-frozen-lockfile
	assert_success
	run diff expected-lock.json web/package-lock.json
	assert_success
}
