#!/usr/bin/env bats

setup() {
	load 'test_helper/common_setup'
	_common_setup
}

teardown() {
	_common_teardown
}

@test "aube diff compares two published versions without a project" {
	run aube diff --diff=is-odd@0.1.2 --diff=is-odd@3.0.1 package.json
	assert_success
	assert_line "diff --git a/package.json b/package.json"
	assert_line "--- a/package.json"
	assert_line "+++ b/package.json"
	assert_line '-  "version": "0.1.2",'
	assert_line '+  "version": "3.0.1",'
	refute_output --partial "index.js b/index.js"
	assert_not_exists node_modules
	assert_not_exists aube-lock.yaml
}

@test "aube diff takes a bare second version" {
	run aube diff --diff=is-odd@0.1.2 --diff=3.0.1 --diff-name-only
	assert_success
	assert_line "index.js"
	assert_line "package.json"
	refute_output --partial "diff --git"
}

@test "aube diff output applies as a patch" {
	mkdir old new
	tar -xzf "$PROJECT_ROOT/test/registry/storage/is-odd/is-odd-0.1.2.tgz" -C old --strip-components=1
	tar -xzf "$PROJECT_ROOT/test/registry/storage/is-odd/is-odd-3.0.1.tgz" -C new --strip-components=1

	aube diff --diff=is-odd@0.1.2 --diff=is-odd@3.0.1 --diff-text >change.patch
	run git -C old apply ../change.patch
	assert_success
	run diff -r old new
	assert_success
}

@test "aube diff compares the installed version with another one" {
	cat >package.json <<'EOF'
{"name":"app","version":"1.0.0","dependencies":{"is-number":"6.0.0"}}
EOF
	run aube install
	assert_success

	run aube diff --diff=is-number@latest package.json
	assert_success
	assert_line '-  "version": "6.0.0",'
	assert_line '+  "version": "7.0.0",'
}

@test "aube diff says when the installed version is already the one asked for" {
	cat >package.json <<'EOF'
{"name":"app","version":"1.0.0","dependencies":{"is-number":"6.0.0"}}
EOF
	run aube install
	assert_success

	run aube diff --diff=is-number@6.0.0
	assert_success
	refute_output --partial "diff --git"
	assert_output --partial "6.0.0"
}

@test "aube diff without --diff explains what to pass" {
	run aube diff
	assert_failure
	assert_output --partial "ERR_AUBE_DIFF_INVALID_ARGUMENT"
	assert_output --partial "--diff"
}

@test "aube diff rejects a version that was never published" {
	run aube diff --diff=is-odd@0.1.2 --diff=is-odd@99.0.0
	assert_failure
	assert_output --partial "ERR_AUBE_NO_MATCHING_VERSION"
}

@test "aube diff follows the range in the current package.json" {
	cat >package.json <<'JSON'
{"name":"app","version":"1.0.0","dependencies":{"is-number":"6.0.0"}}
JSON
	run aube install
	assert_success

	cat >package.json <<'JSON'
{"name":"app","version":"1.0.0","dependencies":{"is-number":"^7.0.0"}}
JSON
	run aube diff --diff=is-number package.json
	assert_success
	assert_line '-  "version": "6.0.0",'
	assert_line '+  "version": "7.0.0",'
}

@test "aube diff asks for a version of a package that package.json does not list" {
	cat >package.json <<'JSON'
{"name":"app","version":"1.0.0","dependencies":{"is-odd":"3.0.1"}}
JSON
	run aube install
	assert_success

	run aube diff --diff=is-number
	assert_failure
	assert_output --partial "ERR_AUBE_DIFF_INVALID_ARGUMENT"
	assert_output --partial "is not a dependency in package.json"

	run aube diff --diff=is-number@7.0.0 package.json
	assert_success
	assert_line '+  "version": "7.0.0",'
}

@test "aube diff leaves the store that installs use alone" {
	run aube diff --diff=is-odd@0.1.2 --diff=is-odd@3.0.1 --diff-name-only
	assert_success
	assert_line "index.js"
	assert_not_exists "$(aube store path)"

	# Nor does it take the store's word for what a release holds.
	run aube store add is-odd@0.1.2 is-odd@3.0.1
	assert_success
	old_index=("$(aube store path)"/index/*/is-odd@0.1.2*.json)
	new_index=("$(aube store path)"/index/*/is-odd@3.0.1*.json)
	assert_file_exists "${old_index[0]}"
	assert_file_exists "${new_index[0]}"
	cp "${old_index[0]}" "${new_index[0]}"
	before="$(cd "$(aube store path)" && find . | sort)"
	run aube diff --diff=is-odd@0.1.2 --diff=is-odd@3.0.1 --diff-name-only
	assert_success
	assert_line "index.js"
	assert_equal "$(cd "$(aube store path)" && find . | sort)" "$before"
}

@test "aube diff does not download from a URL in the lockfile" {
	cat >package.json <<'JSON'
{"name":"app","version":"1.0.0","dependencies":{"is-number":"6.0.0"}}
JSON
	cat >package-lock.json <<'JSON'
{
  "name": "app",
  "version": "1.0.0",
  "lockfileVersion": 3,
  "packages": {
    "": {"name": "app", "version": "1.0.0", "dependencies": {"is-number": "6.0.0"}},
    "node_modules/is-number": {
      "version": "6.0.0",
      "resolved": "http://127.0.0.1:9/is-number-6.0.0.tgz"
    }
  }
}
JSON
	run aube diff --diff=is-number@7.0.0 package.json
	assert_success
	assert_line '-  "version": "6.0.0",'
	assert_line '+  "version": "7.0.0",'
}

@test "aube diff checks the installed version against the lockfile's integrity" {
	cat >package.json <<'JSON'
{"name":"app","version":"1.0.0","dependencies":{"is-number":"6.0.0"}}
JSON
	cat >package-lock.json <<'JSON'
{
  "name": "app",
  "version": "1.0.0",
  "lockfileVersion": 3,
  "packages": {
    "": {"name": "app", "version": "1.0.0", "dependencies": {"is-number": "6.0.0"}},
    "node_modules/is-number": {
      "version": "6.0.0",
      "integrity": "sha512-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=="
    }
  }
}
JSON
	mkdir preview-tmp
	TMPDIR="$PWD/preview-tmp" run aube diff --diff=is-number@7.0.0 package.json
	assert_failure
	assert_output --partial "integrity"
	refute_output --partial "diff --git"
	# The other release's download is cleaned up too.
	run ls -A preview-tmp
	assert_output ""
}

@test "aube diff rejects an unknown flag" {
	run aube diff --diff=is-odd@0.1.2 --diff=is-odd@3.0.1 --diff-nameonly
	assert_failure
	assert_output --partial "ERR_AUBE_DIFF_INVALID_ARGUMENT"
	assert_output --partial "--diff-nameonly"
}
